mod common;

use std::fs::File;
use std::io::{Cursor, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use chunker_core::BUFFER_SIZE;
use chunker_core::error::ChunkerError;
use chunker_core::manifest::{ChunkInfo, Manifest, OriginalFileInfo, save_manifest_atomic};
use chunker_core::merge::{merge_bundle, merge_with_opener_unstable};
use chunker_core::progress::OperationKind;
use chunker_core::security::make_tmp_path;
use chunker_core::split::split_file;
use chunker_core::verify::verify_bundle;

use common::BoundedReader;

fn read_fixture(path: &Path) -> Vec<u8> {
    let mut file = File::open(path).unwrap();
    let mut buf = Vec::new();
    file.read_to_end(&mut buf).unwrap();
    buf
}

fn make_manifest(original_name: &str, data: &[u8], chunk_size: u64) -> (Manifest, Vec<Vec<u8>>) {
    let mut master = blake3::Hasher::new();
    master.update(data);
    let master_hash = master.finalize().to_hex().to_string();

    let mut chunks = Vec::new();
    let mut chunk_data = Vec::new();

    if data.is_empty() {
        // 0 chunks for empty data
    } else {
        for (idx, slice) in data.chunks(chunk_size as usize).enumerate() {
            let mut ch = blake3::Hasher::new();
            ch.update(slice);
            chunks.push(ChunkInfo {
                index: idx,
                file_name: format!("part-{:04}.chk", idx),
                size_bytes: slice.len() as u64,
                blake3: ch.finalize().to_hex().to_string(),
            });
            chunk_data.push(slice.to_vec());
        }
    }

    let manifest = Manifest {
        version: 1,
        hash_algorithm: "blake3".to_string(),
        original_file: OriginalFileInfo {
            name: original_name.to_string(),
            size_bytes: data.len() as u64,
            blake3: master_hash,
        },
        chunk_size_bytes: chunk_size,
        total_chunks: chunks.len(),
        chunks,
    };

    (manifest, chunk_data)
}

fn create_bundle_on_disk(dir: &Path, filename: &str, data: &[u8], chunk_size: u64) -> PathBuf {
    let source_path = dir.join(filename);
    std::fs::write(&source_path, data).unwrap();
    let summary = split_file(&source_path, dir, chunk_size, None, |_| {}).unwrap();
    std::fs::remove_file(&source_path).unwrap();
    summary.bundle_path
}

// -----------------------------------------------------------------------------
// Seam tests
// -----------------------------------------------------------------------------

#[test]
fn test_seam_round_trip_and_chunk_order() {
    let data = common::seeded_bytes(42, 250);
    let (manifest, chunk_data) = make_manifest("test.bin", &data, 100);
    assert_eq!(manifest.chunks.len(), 3);

    let mut writer = Vec::new();
    let mut events = Vec::new();

    let mut opener = |idx: usize| -> std::io::Result<(BoundedReader<Cursor<Vec<u8>>>, u64)> {
        let chunk = &chunk_data[idx];
        Ok((
            BoundedReader::new(Cursor::new(chunk.clone()), 10),
            chunk.len() as u64,
        ))
    };

    merge_with_opener_unstable(&manifest, &mut opener, &mut writer, None, |ev| {
        events.push(ev)
    })
    .unwrap();

    assert_eq!(writer, data);
    assert_eq!(events.len(), 3);

    assert_eq!(events[0].current_chunk, 0);
    assert_eq!(events[0].bytes_processed, 100);
    assert_eq!(events[0].total_chunks, 3);
    assert_eq!(events[0].total_bytes, 250);
    assert_eq!(events[0].operation, OperationKind::Merge);

    assert_eq!(events[1].current_chunk, 1);
    assert_eq!(events[1].bytes_processed, 200);

    assert_eq!(events[2].current_chunk, 2);
    assert_eq!(events[2].bytes_processed, 250);
}

#[test]
fn test_seam_opener_error_propagates() {
    let data = b"hello world";
    let (manifest, _chunks) = make_manifest("test.bin", data, 100);

    let mut writer = Vec::new();
    let mut opener = |_idx: usize| -> std::io::Result<(Cursor<Vec<u8>>, u64)> {
        Err(std::io::Error::new(
            ErrorKind::PermissionDenied,
            "opener denied",
        ))
    };

    let res = merge_with_opener_unstable(&manifest, &mut opener, &mut writer, None, |_| {});
    match res {
        Err(ChunkerError::Io(err)) => {
            assert_eq!(err.kind(), ErrorKind::PermissionDenied);
            assert_eq!(err.to_string(), "opener denied");
        }
        other => panic!("expected ChunkerError::Io(PermissionDenied), got {other:?}"),
    }
}

#[test]
fn test_seam_reader_error_propagates() {
    let data = vec![1u8; 100];
    let (manifest, _chunks) = make_manifest("test.bin", &data, 100);

    let mut writer = Vec::new();
    let mut opener = |_idx: usize| -> std::io::Result<(BoundedReader<common::FailingReader>, u64)> {
        let failing = common::FailingReader::new(
            vec![1u8; 100],
            1,
            std::io::Error::new(ErrorKind::BrokenPipe, "simulated reader error"),
        );
        Ok((BoundedReader::new(failing, 10), 100))
    };

    let res = merge_with_opener_unstable(&manifest, &mut opener, &mut writer, None, |_| {});
    match res {
        Err(ChunkerError::Io(err)) => {
            assert_eq!(err.kind(), ErrorKind::BrokenPipe);
            assert_eq!(err.to_string(), "simulated reader error");
        }
        other => panic!("expected ChunkerError::Io(BrokenPipe), got {other:?}"),
    }
}

struct FailingWriter {
    fail_on_write: usize,
    write_count: usize,
}

impl Write for FailingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.write_count += 1;
        if self.write_count >= self.fail_on_write {
            Err(std::io::Error::new(
                ErrorKind::WriteZero,
                "simulated writer error",
            ))
        } else {
            Ok(buf.len())
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn test_seam_writer_error_propagates() {
    let data = vec![1u8; 100];
    let (manifest, chunks) = make_manifest("test.bin", &data, 100);

    let mut writer = FailingWriter {
        fail_on_write: 1,
        write_count: 0,
    };
    let mut opener = |_idx: usize| -> std::io::Result<(BoundedReader<Cursor<Vec<u8>>>, u64)> {
        Ok((BoundedReader::new(Cursor::new(chunks[0].clone()), 10), 100))
    };

    let res = merge_with_opener_unstable(&manifest, &mut opener, &mut writer, None, |_| {});
    match res {
        Err(ChunkerError::Io(err)) => {
            assert_eq!(err.kind(), ErrorKind::WriteZero);
            assert_eq!(err.to_string(), "simulated writer error");
        }
        other => panic!("expected ChunkerError::Io(WriteZero), got {other:?}"),
    }
}

#[test]
fn test_seam_interrupted_retried() {
    let data = vec![42u8; 100];
    let (manifest, chunks) = make_manifest("test.bin", &data, 100);

    let mut writer = Vec::new();
    let mut opener =
        |_idx: usize| -> std::io::Result<(BoundedReader<common::InterruptingReader>, u64)> {
            let interrupting = common::InterruptingReader::new(chunks[0].clone(), 3);
            Ok((BoundedReader::new(interrupting, 10), 100))
        };

    merge_with_opener_unstable(&manifest, &mut opener, &mut writer, None, |_| {}).unwrap();
    assert_eq!(writer, data);
}

#[test]
fn test_seam_entry_cancellation() {
    let data = vec![42u8; 100];
    let (manifest, _chunks) = make_manifest("test.bin", &data, 100);

    let cancel_token = Arc::new(AtomicBool::new(true));
    let mut writer = Vec::new();
    let mut opens = 0;
    let mut events = 0;

    let mut opener = |_idx: usize| -> std::io::Result<(Cursor<Vec<u8>>, u64)> {
        opens += 1;
        Ok((Cursor::new(vec![42u8; 100]), 100))
    };

    let res = merge_with_opener_unstable(
        &manifest,
        &mut opener,
        &mut writer,
        Some(&cancel_token),
        |_| events += 1,
    );

    match res {
        Err(ref err @ ChunkerError::Cancelled) => {
            assert_eq!(err.to_string(), "Operation cancelled by user");
        }
        other => panic!("expected Cancelled, got {other:?}"),
    }
    assert_eq!(opens, 0);
    assert_eq!(writer.len(), 0);
    assert_eq!(events, 0);
}

#[test]
fn test_seam_loop_top_cancellation() {
    let data = vec![42u8; 100];
    let (manifest, _chunks) = make_manifest("test.bin", &data, 100);

    let cancel_token = Arc::new(AtomicBool::new(false));
    let mut writer = Vec::new();
    let mut events = 0;

    let token_clone = Arc::clone(&cancel_token);
    let shared_calls = Arc::new(AtomicUsize::new(0));
    let sc_clone = Arc::clone(&shared_calls);

    let mut opener =
        move |_idx: usize| -> std::io::Result<(BoundedReader<common::ShortReadReader>, u64)> {
            let short = common::ShortReadReader::new(vec![42u8; 100], 40);
            Ok((
                BoundedReader::with_shared_calls(short, 10, Arc::clone(&sc_clone)),
                100,
            ))
        };

    let res = merge_with_opener_unstable(
        &manifest,
        &mut opener,
        &mut writer,
        Some(&cancel_token),
        |_| {
            events += 1;
            token_clone.store(true, Ordering::SeqCst);
        },
    );

    match res {
        Err(ref err @ ChunkerError::Cancelled) => {
            assert_eq!(err.to_string(), "Operation cancelled by user");
        }
        other => panic!("expected Cancelled, got {other:?}"),
    }
    assert_eq!(events, 1);
    assert_eq!(shared_calls.load(Ordering::SeqCst), 1);
    assert_eq!(writer.len(), 40);
}

#[test]
fn test_seam_metadata_mismatch() {
    let data = vec![42u8; 100];
    let (manifest, _chunks) = make_manifest("test.bin", &data, 100);

    let mut writer = Vec::new();
    let shared_calls = Arc::new(AtomicUsize::new(0));
    let sc = Arc::clone(&shared_calls);

    let mut opener = move |_idx: usize| -> std::io::Result<(BoundedReader<Cursor<Vec<u8>>>, u64)> {
        Ok((
            BoundedReader::with_shared_calls(Cursor::new(vec![42u8; 90]), 10, Arc::clone(&sc)),
            90,
        ))
    };

    let res = merge_with_opener_unstable(&manifest, &mut opener, &mut writer, None, |_| {});
    match res {
        Err(ChunkerError::SizeMismatch {
            file,
            expected,
            actual,
        }) => {
            assert_eq!(file, "part-0000.chk");
            assert_eq!(expected, 100);
            assert_eq!(actual, 90);
        }
        other => panic!("expected SizeMismatch, got {other:?}"),
    }
    assert_eq!(shared_calls.load(Ordering::SeqCst), 0);
    assert_eq!(writer.len(), 0);
}

#[test]
fn test_seam_early_eof_short_reader() {
    let data = vec![42u8; 100];
    let (manifest, _chunks) = make_manifest("test.bin", &data, 100);

    let mut writer = Vec::new();
    let mut opener = |_idx: usize| -> std::io::Result<(BoundedReader<Cursor<Vec<u8>>>, u64)> {
        // Delivers 50 bytes then EOF; reports metadata length 100
        Ok((BoundedReader::new(Cursor::new(vec![42u8; 50]), 5), 100))
    };

    let res = merge_with_opener_unstable(&manifest, &mut opener, &mut writer, None, |_| {});
    match res {
        Err(ChunkerError::SizeMismatch {
            file,
            expected,
            actual,
        }) => {
            assert_eq!(file, "part-0000.chk");
            assert_eq!(expected, 100);
            assert_eq!(actual, 50);
            assert_eq!(
                format!(
                    "{}",
                    ChunkerError::SizeMismatch {
                        file,
                        expected,
                        actual
                    }
                ),
                "Chunk size mismatch for part-0000.chk: expected 100 bytes, got 50 bytes"
            );
        }
        other => panic!("expected SizeMismatch, got {other:?}"),
    }
}

#[test]
fn test_seam_chunk_hash_failure() {
    let data = vec![42u8; 100];
    let (manifest, _chunks) = make_manifest("test.bin", &data, 100);

    let mut writer = Vec::new();
    let mut corrupted = vec![42u8; 100];
    corrupted[0] ^= 0xff;
    let corrupted_hash = blake3::hash(&corrupted).to_hex().to_string();

    let mut opener = |_idx: usize| -> std::io::Result<(BoundedReader<Cursor<Vec<u8>>>, u64)> {
        Ok((BoundedReader::new(Cursor::new(corrupted.clone()), 5), 100))
    };

    let res = merge_with_opener_unstable(&manifest, &mut opener, &mut writer, None, |_| {});
    match res {
        Err(ChunkerError::HashMismatch {
            file,
            expected,
            actual,
        }) => {
            assert_eq!(file, "part-0000.chk");
            assert_eq!(expected, manifest.chunks[0].blake3);
            assert_eq!(actual, corrupted_hash);
            assert_eq!(
                format!(
                    "{}",
                    ChunkerError::HashMismatch {
                        file: file.clone(),
                        expected: expected.clone(),
                        actual: actual.clone(),
                    }
                ),
                format!("Hash mismatch for part-0000.chk: expected {expected}, got {actual}")
            );
        }
        other => panic!("expected HashMismatch, got {other:?}"),
    }
}

#[test]
fn test_seam_master_hash_failure() {
    let data = vec![42u8; 100];
    let (mut manifest, chunks) = make_manifest("test.bin", &data, 100);
    let original_hash = manifest.original_file.blake3.clone();
    manifest.original_file.blake3 = "0".repeat(64);

    let mut writer = Vec::new();
    let mut opener = |_idx: usize| -> std::io::Result<(BoundedReader<Cursor<Vec<u8>>>, u64)> {
        Ok((BoundedReader::new(Cursor::new(chunks[0].clone()), 5), 100))
    };

    let res = merge_with_opener_unstable(&manifest, &mut opener, &mut writer, None, |_| {});
    match res {
        Err(ChunkerError::HashMismatch {
            file,
            expected,
            actual,
        }) => {
            assert_eq!(file, "test.bin");
            assert_eq!(expected, "0".repeat(64));
            assert_eq!(actual, original_hash);
            assert_eq!(
                format!(
                    "{}",
                    ChunkerError::HashMismatch {
                        file: file.clone(),
                        expected: expected.clone(),
                        actual: actual.clone(),
                    }
                ),
                format!(
                    "Hash mismatch for test.bin: expected {}, got {original_hash}",
                    "0".repeat(64)
                )
            );
        }
        other => panic!("expected HashMismatch, got {other:?}"),
    }
}

#[test]
fn test_seam_surplus_probe() {
    let data = vec![42u8; 100];
    let (manifest, _chunks) = make_manifest("test.bin", &data, 100);

    let mut surplus_data = vec![42u8; 100];
    surplus_data.extend_from_slice(&[99u8; 5]); // 105 bytes total

    let shared_calls = Arc::new(AtomicUsize::new(0));
    let sc = Arc::clone(&shared_calls);
    let mut writer = Vec::new();
    let mut events = 0;

    let mut opener = move |_idx: usize| -> std::io::Result<(BoundedReader<Cursor<Vec<u8>>>, u64)> {
        Ok((
            BoundedReader::with_shared_calls(
                Cursor::new(surplus_data.clone()),
                10,
                Arc::clone(&sc),
            ),
            100,
        ))
    };

    let res =
        merge_with_opener_unstable(&manifest, &mut opener, &mut writer, None, |_| events += 1);
    match res {
        Err(ChunkerError::SizeMismatch {
            file,
            expected,
            actual,
        }) => {
            assert_eq!(file, "part-0000.chk");
            assert_eq!(expected, 100);
            assert_eq!(actual, 105);
            assert_eq!(
                format!(
                    "{}",
                    ChunkerError::SizeMismatch {
                        file,
                        expected,
                        actual
                    }
                ),
                "Chunk size mismatch for part-0000.chk: expected 100 bytes, got 105 bytes"
            );
        }
        other => panic!("expected SizeMismatch, got {other:?}"),
    }
    assert_eq!(shared_calls.load(Ordering::SeqCst), 2); // 1 payload read, 1 probe read
    assert_eq!(events, 1);
    assert_eq!(writer.len(), 100); // Only payload bytes written
}

#[test]
fn test_seam_surplus_probe_one_byte_with_more_available() {
    let data = vec![42u8; 100];
    let (manifest, _chunks) = make_manifest("test.bin", &data, 100);

    // Custom reader: first read delivers 100 bytes, second read delivers 1 byte with more available
    struct OneSurplusReader {
        data: Vec<u8>,
        read_count: usize,
    }
    impl Read for OneSurplusReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.read_count += 1;
            if self.read_count == 1 {
                let to_copy = buf.len().min(100);
                buf[..to_copy].copy_from_slice(&self.data[..to_copy]);
                Ok(to_copy)
            } else if self.read_count == 2 {
                buf[0] = 0xee;
                Ok(1)
            } else {
                buf[0] = 0xff;
                Ok(1)
            }
        }
    }

    let shared_calls = Arc::new(AtomicUsize::new(0));
    let sc = Arc::clone(&shared_calls);
    let mut writer = Vec::new();
    let mut events = 0;

    let mut opener = move |_idx: usize| -> std::io::Result<(BoundedReader<OneSurplusReader>, u64)> {
        let r = OneSurplusReader {
            data: vec![42u8; 100],
            read_count: 0,
        };
        Ok((
            BoundedReader::with_shared_calls(r, 10, Arc::clone(&sc)),
            100,
        ))
    };

    let res =
        merge_with_opener_unstable(&manifest, &mut opener, &mut writer, None, |_| events += 1);
    match res {
        Err(ChunkerError::SizeMismatch {
            file,
            expected,
            actual,
        }) => {
            assert_eq!(file, "part-0000.chk");
            assert_eq!(expected, 100);
            assert_eq!(actual, 101);
            assert_eq!(
                format!(
                    "{}",
                    ChunkerError::SizeMismatch {
                        file,
                        expected,
                        actual
                    }
                ),
                "Chunk size mismatch for part-0000.chk: expected 100 bytes, got 101 bytes"
            );
        }
        other => panic!("expected SizeMismatch, got {other:?}"),
    }
    assert_eq!(shared_calls.load(Ordering::SeqCst), 2);
    assert_eq!(events, 1);
    assert_eq!(writer.len(), 100);
}

#[test]
fn test_seam_surplus_probe_precedence_over_cancellation() {
    let data = vec![42u8; 100];
    let (manifest, _chunks) = make_manifest("test.bin", &data, 100);

    struct OneSurplusReader {
        data: Vec<u8>,
        read_count: usize,
    }
    impl Read for OneSurplusReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.read_count += 1;
            if self.read_count == 1 {
                let to_copy = buf.len().min(100);
                buf[..to_copy].copy_from_slice(&self.data[..to_copy]);
                Ok(to_copy)
            } else if self.read_count == 2 {
                buf[0] = 0xee;
                Ok(1)
            } else {
                buf[0] = 0xff;
                Ok(1)
            }
        }
    }

    let cancel_token = Arc::new(AtomicBool::new(false));
    let token_clone = Arc::clone(&cancel_token);
    let mut writer = Vec::new();
    let mut events = 0;

    let mut opener = move |_idx: usize| -> std::io::Result<(BoundedReader<OneSurplusReader>, u64)> {
        let r = OneSurplusReader {
            data: vec![42u8; 100],
            read_count: 0,
        };
        Ok((BoundedReader::new(r, 10), 100))
    };

    let res = merge_with_opener_unstable(
        &manifest,
        &mut opener,
        &mut writer,
        Some(&cancel_token),
        |_| {
            events += 1;
            token_clone.store(true, Ordering::SeqCst);
        },
    );

    match res {
        Err(ChunkerError::SizeMismatch {
            file,
            expected,
            actual,
        }) => {
            assert_eq!(file, "part-0000.chk");
            assert_eq!(expected, 100);
            assert_eq!(actual, 101);
            assert_eq!(
                format!(
                    "{}",
                    ChunkerError::SizeMismatch {
                        file,
                        expected,
                        actual
                    }
                ),
                "Chunk size mismatch for part-0000.chk: expected 100 bytes, got 101 bytes"
            );
        }
        other => panic!("expected SizeMismatch, got {other:?}"),
    }
    assert_eq!(events, 1);
    assert_eq!(writer.len(), 100);
}

#[test]
fn test_seam_buffer_size_slices() {
    let size = 2 * BUFFER_SIZE as u64;
    let data = vec![77u8; size as usize];
    let (manifest, chunks) = make_manifest("test.bin", &data, size);

    #[derive(Clone)]
    struct SliceRecordingReader {
        data: Vec<u8>,
        pos: usize,
        slice_lengths: Arc<std::sync::Mutex<Vec<usize>>>,
    }

    impl Read for SliceRecordingReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.slice_lengths.lock().unwrap().push(buf.len());
            if self.pos >= self.data.len() {
                Ok(0)
            } else {
                let to_copy = buf.len().min(self.data.len() - self.pos);
                buf[..to_copy].copy_from_slice(&self.data[self.pos..self.pos + to_copy]);
                self.pos += to_copy;
                Ok(to_copy)
            }
        }
    }

    let recorded = Arc::new(std::sync::Mutex::new(Vec::new()));
    let rec_clone = Arc::clone(&recorded);

    let mut writer = Vec::new();
    let mut opener =
        move |_idx: usize| -> std::io::Result<(BoundedReader<SliceRecordingReader>, u64)> {
            let r = SliceRecordingReader {
                data: chunks[0].clone(),
                pos: 0,
                slice_lengths: Arc::clone(&rec_clone),
            };
            // Allow up to 600 calls so the 4 KiB mutation fails the slice assertion instead of call limit
            Ok((BoundedReader::new(r, 600), size))
        };

    merge_with_opener_unstable(&manifest, &mut opener, &mut writer, None, |_| {}).unwrap();

    let slices = recorded.lock().unwrap().clone();
    assert_eq!(
        slices,
        vec![BUFFER_SIZE, BUFFER_SIZE, BUFFER_SIZE],
        "expected exactly three BUFFER_SIZE slices (two payload, one probe)"
    );
    assert_eq!(writer.len(), size as usize);
}

#[test]
fn test_seam_empty_bundle() {
    let (manifest, _chunks) = make_manifest("empty.bin", &[], 100);
    assert_eq!(manifest.chunks.len(), 0);

    let mut writer = Vec::new();
    let mut events = 0;
    let mut opens = 0;

    let mut opener = |_idx: usize| -> std::io::Result<(Cursor<Vec<u8>>, u64)> {
        opens += 1;
        Ok((Cursor::new(Vec::new()), 0))
    };

    merge_with_opener_unstable(&manifest, &mut opener, &mut writer, None, |_| events += 1).unwrap();

    assert_eq!(opens, 0);
    assert_eq!(writer.len(), 0);
    assert_eq!(events, 0);
}

// -----------------------------------------------------------------------------
// Real-file wrapper tests
// -----------------------------------------------------------------------------

#[test]
fn test_wrapper_round_trip() {
    let temp = common::make_temp_dir();
    let data = common::seeded_bytes(1234, 2 * 1024 * 1024 + 500);
    let bundle = create_bundle_on_disk(temp.path(), "data.bin", &data, 1024 * 1024);

    let out_dir = temp.path().join("output");
    std::fs::create_dir_all(&out_dir).unwrap();

    let dest = merge_bundle(&bundle, Some(&out_dir), false, None, |_| {}).unwrap();
    assert_eq!(dest, out_dir.join("data.bin"));

    let read_back = read_fixture(&dest);
    assert_eq!(read_back, data);
}

#[test]
fn test_wrapper_empty_bundle() {
    let temp = common::make_temp_dir();
    let bundle = create_bundle_on_disk(temp.path(), "empty.txt", &[], 1024 * 1024);

    let mut events = 0;
    let out_path = temp.path().join("merged_empty.txt");
    let dest = merge_bundle(&bundle, Some(&out_path), false, None, |_| events += 1).unwrap();

    assert_eq!(dest, out_path);
    assert_eq!(events, 0);
    assert!(dest.is_file());
    assert_eq!(std::fs::metadata(&dest).unwrap().len(), 0);
}

#[test]
fn test_wrapper_default_output_beside_bundle() {
    let temp = common::make_temp_dir();
    let data = b"placed beside bundle";
    let bundle = create_bundle_on_disk(temp.path(), "beside.bin", data, 1024 * 1024);

    let dest = merge_bundle(&bundle, None, false, None, |_| {}).unwrap();
    let expected = temp.path().join("beside.bin");
    assert_eq!(dest, expected);
    assert_eq!(read_fixture(&dest), data);
}

#[test]
fn test_wrapper_explicit_directory_output() {
    let temp = common::make_temp_dir();
    let data = b"explicit directory";
    let bundle = create_bundle_on_disk(temp.path(), "file.bin", data, 1024 * 1024);

    let target_dir = temp.path().join("target_dir");
    std::fs::create_dir_all(&target_dir).unwrap();

    let dest = merge_bundle(&bundle, Some(&target_dir), false, None, |_| {}).unwrap();
    assert_eq!(dest, target_dir.join("file.bin"));
    assert_eq!(read_fixture(&dest), data);
}

#[test]
fn test_wrapper_explicit_file_output() {
    let temp = common::make_temp_dir();
    let data = b"explicit file path";
    let bundle = create_bundle_on_disk(temp.path(), "orig.bin", data, 1024 * 1024);

    let explicit_file = temp.path().join("custom_name.dat");
    let dest = merge_bundle(&bundle, Some(&explicit_file), false, None, |_| {}).unwrap();

    assert_eq!(dest, explicit_file);
    assert_eq!(read_fixture(&dest), data);
}

#[test]
fn test_wrapper_bundle_not_a_directory() {
    let temp = common::make_temp_dir();
    let bundle_dir = create_bundle_on_disk(temp.path(), "empty.txt", &[], 1024 * 1024);
    let manifest_file = bundle_dir.join("manifest.json");
    assert!(manifest_file.is_file());

    let res = merge_bundle(&manifest_file, None, false, None, |_| {});
    match res {
        Err(ChunkerError::InvalidArgument(msg)) => {
            assert_eq!(
                msg,
                format!(
                    "Bundle path must be a directory: {}",
                    manifest_file.display()
                )
            );
            assert_eq!(
                format!("{}", ChunkerError::InvalidArgument(msg)),
                format!(
                    "Invalid argument: Bundle path must be a directory: {}",
                    manifest_file.display()
                )
            );
        }
        other => panic!("expected InvalidArgument, got {other:?}"),
    }

    // Assert no output or temp file created in bundle_dir or parent
    assert!(!temp.path().join("empty.txt").exists());
    assert!(!temp.path().join("empty.txt.tmp").exists());
}

#[test]
fn test_wrapper_entry_cancellation_before_directory_check() {
    let temp = common::make_temp_dir();
    let not_a_dir = temp.path().join("some_file.txt");
    std::fs::write(&not_a_dir, b"not a dir").unwrap();

    let cancel_token = Arc::new(AtomicBool::new(true));
    let res = merge_bundle(&not_a_dir, None, false, Some(&cancel_token), |_| {});
    match res {
        Err(ref err @ ChunkerError::Cancelled) => {
            assert_eq!(err.to_string(), "Operation cancelled by user");
        }
        other => panic!("expected Cancelled, got {other:?}"),
    }
}

#[test]
fn test_wrapper_missing_parent_one_level() {
    let temp = common::make_temp_dir();
    let bundle = create_bundle_on_disk(temp.path(), "data.bin", b"hello", 1024 * 1024);

    let nonexistent_parent = temp.path().join("missing_parent");
    let explicit_dest = nonexistent_parent.join("data.bin");

    let res = merge_bundle(&bundle, Some(&explicit_dest), false, None, |_| {});
    match res {
        Err(ChunkerError::Io(err)) => {
            assert_eq!(err.kind(), ErrorKind::NotFound);
            assert_eq!(
                err.to_string(),
                format!(
                    "Output parent directory does not exist: {}",
                    nonexistent_parent.display()
                )
            );
            assert_eq!(
                format!("{}", ChunkerError::Io(err)),
                format!(
                    "I/O error: Output parent directory does not exist: {}",
                    nonexistent_parent.display()
                )
            );
        }
        other => panic!("expected Io(NotFound), got {other:?}"),
    }

    assert!(!nonexistent_parent.exists());
    assert!(!explicit_dest.exists());
}

#[test]
fn test_wrapper_missing_parent_two_levels() {
    let temp = common::make_temp_dir();
    let bundle = create_bundle_on_disk(temp.path(), "data.bin", b"hello", 1024 * 1024);

    let missing_level1 = temp.path().join("lvl1");
    let missing_level2 = missing_level1.join("lvl2");
    let explicit_dest = missing_level2.join("data.bin");

    let res = merge_bundle(&bundle, Some(&explicit_dest), false, None, |_| {});
    match res {
        Err(ChunkerError::Io(err)) => {
            assert_eq!(err.kind(), ErrorKind::NotFound);
            assert_eq!(
                err.to_string(),
                format!(
                    "Output parent directory does not exist: {}",
                    missing_level2.display()
                )
            );
            assert_eq!(
                format!("{}", ChunkerError::Io(err)),
                format!(
                    "I/O error: Output parent directory does not exist: {}",
                    missing_level2.display()
                )
            );
        }
        other => panic!("expected Io(NotFound), got {other:?}"),
    }

    assert!(!missing_level1.exists());
    assert!(!missing_level2.exists());
    assert!(!explicit_dest.exists());
}

#[test]
fn test_wrapper_parent_is_a_file() {
    let temp = common::make_temp_dir();
    let bundle = create_bundle_on_disk(temp.path(), "data.bin", b"hello", 1024 * 1024);

    let parent_file = temp.path().join("parent_file.txt");
    std::fs::write(&parent_file, b"i am a file").unwrap();
    let explicit_dest = parent_file.join("data.bin");

    let res = merge_bundle(&bundle, Some(&explicit_dest), false, None, |_| {});
    match res {
        Err(ChunkerError::Io(err)) => {
            assert_eq!(err.kind(), ErrorKind::NotFound);
            assert_eq!(
                err.to_string(),
                format!(
                    "Output parent directory does not exist: {}",
                    parent_file.display()
                )
            );
            assert_eq!(
                format!("{}", ChunkerError::Io(err)),
                format!(
                    "I/O error: Output parent directory does not exist: {}",
                    parent_file.display()
                )
            );
        }
        other => panic!("expected Io(NotFound), got {other:?}"),
    }
}

#[test]
fn test_wrapper_disk_space_order() {
    let temp = common::make_temp_dir();
    let huge_size = 100 * 1024 * 1024 * 1024 * 1024u64; // 100 TiB
    let manifest = Manifest {
        version: 1,
        hash_algorithm: "blake3".to_string(),
        original_file: OriginalFileInfo {
            name: "huge.bin".to_string(),
            size_bytes: huge_size,
            blake3: "0".repeat(64),
        },
        chunk_size_bytes: huge_size,
        total_chunks: 1,
        chunks: vec![ChunkInfo {
            index: 0,
            file_name: "part-0000.chk".to_string(),
            size_bytes: huge_size,
            blake3: "0".repeat(64),
        }],
    };

    let bundle_dir = temp.path().join("huge.chunks");
    std::fs::create_dir_all(&bundle_dir).unwrap();
    save_manifest_atomic(&bundle_dir, &manifest).unwrap();

    let dest = temp.path().join("huge.bin");
    let tmp_path = make_tmp_path(&dest);
    // Put a directory at the expected .tmp path to detect if temp open was attempted
    std::fs::create_dir_all(&tmp_path).unwrap();

    let res = merge_bundle(&bundle_dir, Some(&dest), false, None, |_| {});
    match res {
        Err(
            ref err @ ChunkerError::InsufficientSpace {
                required,
                available,
                ref target,
            },
        ) => {
            assert_eq!(required, huge_size);
            assert!(available < required);
            assert_eq!(target, temp.path());
            let expected_msg = format!(
                "Insufficient disk space on {}: required {} bytes, available {} bytes",
                temp.path().display(),
                huge_size,
                available
            );
            assert_eq!(err.to_string(), expected_msg);
        }
        other => panic!("expected InsufficientSpace, got {other:?}"),
    }

    // Assert the directory at .tmp path was left untouched
    assert!(tmp_path.is_dir());

    // With the same space deficit, the final directory must win instead.
    std::fs::create_dir(&dest).unwrap();
    for force in [false, true] {
        let result = merge_bundle(&bundle_dir, None, force, None, |_| panic!("payload"));
        destination::directory_error(result, &dest);
        assert!(tmp_path.is_dir());
        assert_eq!(std::fs::read_dir(&dest).unwrap().count(), 0);
    }
}

#[test]
fn test_wrapper_existing_destination_without_force_early() {
    let temp = common::make_temp_dir();
    let data = b"merged content";
    let bundle = create_bundle_on_disk(temp.path(), "conflict.bin", data, 1024 * 1024);

    let dest = temp.path().join("existing.bin");
    std::fs::write(&dest, b"existing content").unwrap();

    let mut events = 0;
    let res = merge_bundle(&bundle, Some(&dest), false, None, |_| events += 1);
    match res {
        Err(ref err @ ChunkerError::DestinationAlreadyExists(ref path)) => {
            assert_eq!(path, &dest);
            let expected_msg = format!(
                "Destination already exists: {}. Use --force to overwrite.",
                dest.display()
            );
            assert_eq!(err.to_string(), expected_msg);
        }
        other => panic!("expected DestinationAlreadyExists, got {other:?}"),
    }

    assert_eq!(events, 0);
    assert_eq!(read_fixture(&dest), b"existing content");
    assert!(!make_tmp_path(&dest).exists());
}

#[test]
fn test_wrapper_existing_destination_with_force() {
    let temp = common::make_temp_dir();
    let data = b"new merged content";
    let bundle = create_bundle_on_disk(temp.path(), "overwrite.bin", data, 1024 * 1024);

    let dest = temp.path().join("target.bin");
    std::fs::write(&dest, b"old content").unwrap();

    let res = merge_bundle(&bundle, Some(&dest), true, None, |_| {}).unwrap();
    assert_eq!(res, dest);
    assert_eq!(read_fixture(&dest), data);
}

#[test]
fn test_wrapper_late_overwrite_check() {
    let temp = common::make_temp_dir();
    let data = vec![42u8; 100];
    let bundle = create_bundle_on_disk(temp.path(), "late.bin", &data, 1024 * 1024);

    let dest = temp.path().join("late.bin");
    assert!(!dest.exists());

    let dest_clone = dest.clone();
    let res = merge_bundle(&bundle, Some(&dest), false, None, move |_ev| {
        // Create destination during progress
        std::fs::write(&dest_clone, b"created mid-flight").unwrap();
    });

    match res {
        Err(ref err @ ChunkerError::DestinationAlreadyExists(ref path)) => {
            assert_eq!(path, &dest);
            let expected_msg = format!(
                "Destination already exists: {}. Use --force to overwrite.",
                dest.display()
            );
            assert_eq!(err.to_string(), expected_msg);
        }
        other => panic!("expected DestinationAlreadyExists, got {other:?}"),
    }

    assert_eq!(read_fixture(&dest), b"created mid-flight");
    assert!(!make_tmp_path(&dest).exists());
}

mod explicit_output {
    use super::*;
    use std::fs;

    fn folder_error(error: ChunkerError, kind: ErrorKind, path: &Path) {
        let message = match kind {
            ErrorKind::NotFound => "Output directory does not exist",
            ErrorKind::NotADirectory => "Output path is not a directory",
            _ => panic!("unexpected fixture error: {kind:?}"),
        };
        assert!(
            matches!(&error, ChunkerError::Io(e) if e.kind() == kind),
            "{error:?}"
        );
        assert_eq!(
            error.to_string(),
            format!("I/O error: {message}: {}", path.display())
        );
    }

    #[test]
    fn empty_is_not_omitted() {
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        // The old empty-output path opens ".tmp" in the working directory.
        // Only exercise it in a child whose empty cwd the parent owns.
        const NAME: &str = "explicit_output::empty_is_not_omitted";
        const KEY: &str = "CHUNKER_EMPTY_OUTPUT_FIXTURE";
        let Some(dir) = std::env::var_os(KEY) else {
            let temp = common::make_temp_dir();
            let mut child = Command::new(std::env::current_exe().unwrap())
                .current_dir(temp.path())
                .env(KEY, temp.path())
                .args(["--exact", NAME, "--skip"])
                .arg(temp.path())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let start = Instant::now();
            loop {
                if let Some(status) = child.try_wait().unwrap() {
                    let output = child.wait_with_output().unwrap();
                    assert!(
                        status.success(),
                        "{}",
                        String::from_utf8_lossy(&output.stdout)
                    );
                    break;
                }
                if start.elapsed() > Duration::from_secs(30) {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("empty-output child timed out");
                }
                std::thread::yield_now();
            }
            assert_eq!(read_fixture(&temp.path().join("complete")), b"done");
            return;
        };
        assert!(std::env::args_os().any(|arg| arg == dir));
        let root = Path::new(&dir);
        assert_eq!(fs::canonicalize(".").unwrap(), root.canonicalize().unwrap());
        assert_eq!(fs::read_dir(root).unwrap().count(), 0);
        for data in [vec![42; BUFFER_SIZE + 5], vec![]] {
            for force in [false, true] {
                let fixture = tempfile::tempdir_in(root).unwrap();
                let bundle =
                    create_bundle_on_disk(fixture.path(), "data.bin", &data, BUFFER_SIZE as u64);
                let dest = fixture.path().join("data.bin");
                let members = snapshot_dir_entries(&bundle);
                for occupied in [false, true] {
                    if occupied {
                        fs::write(".tmp", b"KEEP").unwrap();
                    }
                    let before = snapshot_dir_entries(root);
                    let mut events = 0;
                    let err =
                        merge_bundle(&bundle, Some(Path::new("")), force, None, |_| events += 1)
                            .unwrap_err();
                    assert_eq!(events, 0, "{err:?}");
                    assert!(matches!(err, ChunkerError::InvalidArgument(_)), "{err:?}");
                    assert_eq!(
                        err.to_string(),
                        "Invalid argument: Merge output path cannot be empty. Omit the output argument to use the default destination."
                    );
                    assert_eq!(snapshot_dir_entries(root), before);
                    assert!(!dest.exists() && !make_tmp_path(&dest).exists());

                    let result = merge_bundle(&bundle, None, force, None, |_| events += 1).unwrap();
                    assert_eq!(result.as_os_str(), dest.as_os_str());
                    assert_eq!(events, if data.is_empty() { 0 } else { 2 });
                    assert_eq!(read_fixture(&dest), data);
                    assert_eq!(snapshot_dir_entries(root), before);
                    assert_eq!(snapshot_dir_entries(&bundle), members);
                    assert!(!make_tmp_path(&dest).exists());
                    fs::remove_file(&dest).unwrap();
                    if occupied {
                        fs::remove_file(".tmp").unwrap();
                    }
                }
            }
        }
        fs::write("complete", b"done").unwrap();
    }

    #[test]
    fn earlier_errors_win() {
        let temp = common::make_temp_dir();
        let missing = temp.path().join("missing");
        let bundle = create_bundle_on_disk(temp.path(), "data.bin", b"NEW", BUFFER_SIZE as u64);
        let mut bad = make_manifest("data.bin", b"NEW", BUFFER_SIZE as u64).0;
        bad.version = 99;
        fs::write(
            bundle.join("manifest.json"),
            serde_json::to_vec(&bad).unwrap(),
        )
        .unwrap();
        for force in [false, true] {
            let check = |input: &Path, token| {
                merge_bundle(input, Some(Path::new("")), force, token, |_| {
                    panic!("progress")
                })
                .unwrap_err()
            };
            let token = Arc::new(AtomicBool::new(true));
            let err = check(&missing, Some(&token));
            assert!(matches!(err, ChunkerError::Cancelled));
            assert_eq!(err.to_string(), "Operation cancelled by user");
            let err = check(&missing, None);
            let native = File::open(missing.join("manifest.json")).unwrap_err();
            assert!(
                matches!(&err, ChunkerError::Io(e) if e.kind() == ErrorKind::NotFound && e.raw_os_error() == native.raw_os_error())
            );
            assert_eq!(err.to_string(), format!("I/O error: {native}"));
            let err = check(&bundle, None);
            assert!(matches!(err, ChunkerError::InvalidManifest(_)));
            assert_eq!(
                err.to_string(),
                "Invalid manifest: Unsupported version or hash algorithm"
            );
        }
    }

    #[test]
    fn required_folders() {
        let temp = common::make_temp_dir();
        let root = temp.path();
        let bundle = create_bundle_on_disk(root, "data.bin", b"NEW", BUFFER_SIZE as u64);
        fs::write(root.join("file"), b"KEEP").unwrap();
        fs::create_dir(root.join("out")).unwrap();
        let before = snapshot_dir_entries(root);
        for force in [false, true] {
            for spelling in ["missing/", "missing/.", "file/", "file/."] {
                let path = root.join(spelling);
                let kind = match fs::metadata(&path) {
                    Ok(meta) => {
                        assert!(!meta.is_dir());
                        ErrorKind::NotADirectory
                    }
                    Err(e) => e.kind(),
                };
                let err = merge_bundle(&bundle, Some(&path), force, None, |_| panic!("progress"))
                    .unwrap_err();
                folder_error(err, kind, &path);
                assert_eq!(snapshot_dir_entries(root), before);
            }
            for spelling in ["out/", "out/.", "out/.."] {
                let path = root.join(spelling);
                let expected = path.join("data.bin");
                let mut events = 0;
                let result =
                    merge_bundle(&bundle, Some(&path), force, None, |_| events += 1).unwrap();
                assert_eq!(result.as_os_str(), expected.as_os_str());
                assert_eq!(events, 1);
                assert_eq!(read_fixture(&expected), b"NEW");
                assert!(!make_tmp_path(&expected).exists());
                fs::remove_file(expected).unwrap();
            }
        }
    }

    #[test]
    fn required_folder_links() {
        let temp = common::make_temp_dir();
        let root = temp.path();
        if !probe_symlink_kind_1314(root, "required_folder_links", create_dir_symlink, true) {
            return;
        }
        let bundle = create_bundle_on_disk(root, "data.bin", b"NEW", BUFFER_SIZE as u64);
        let target = root.join("target");
        fs::create_dir(&target).unwrap();
        create_dir_symlink(&target, &root.join("link")).unwrap();
        let cycle = root.join("cycle");
        create_dir_symlink(&cycle, &cycle).unwrap();
        let folder = root.join("link/.");
        let loop_path = cycle.join(".");
        let native = fs::metadata(&loop_path).unwrap_err();
        assert!(!matches!(
            native.kind(),
            ErrorKind::NotFound | ErrorKind::NotADirectory
        ));
        for force in [false, true] {
            let err = merge_bundle(&bundle, Some(&loop_path), force, None, |_| {
                panic!("progress")
            })
            .unwrap_err();
            assert!(
                matches!(&err, ChunkerError::Io(e) if e.kind() == native.kind() && e.raw_os_error() == native.raw_os_error())
            );
            assert_eq!(err.to_string(), format!("I/O error: {native}"));
            let result = merge_bundle(&bundle, Some(&folder), force, None, |_| {}).unwrap();
            assert_eq!(result.as_os_str(), folder.join("data.bin").as_os_str());
            assert_eq!(read_fixture(&target.join("data.bin")), b"NEW");
            assert_eq!(fs::read_link(root.join("link")).unwrap(), target);
            assert_eq!(fs::read_dir(&target).unwrap().count(), 1);
        }
    }

    #[test]
    fn missing_dotdot_native_selection() {
        let cwd = std::env::current_dir().unwrap();
        for force in [false, true] {
            let temp = tempfile::tempdir_in(&cwd).unwrap();
            let root = temp.path();
            let bundle = create_bundle_on_disk(root, "data.bin", b"NEW", BUFFER_SIZE as u64);
            let members = snapshot_dir_entries(&bundle);
            let dest = root.join("data.bin");
            fs::write(&dest, b"KEEP").unwrap();
            fs::write(root.join("neighbor"), b"SAFE").unwrap();
            let output = root.strip_prefix(&cwd).unwrap().join("missing/..");
            assert!(!root.join("missing").try_exists().unwrap());
            #[cfg(windows)]
            assert!(fs::metadata(&output).unwrap().is_dir());
            #[cfg(unix)]
            assert_eq!(
                fs::metadata(&output).unwrap_err().kind(),
                ErrorKind::NotFound
            );
            let mut progress = vec![];
            let result = merge_bundle(&bundle, Some(&output), force, None, |e| {
                progress.push(e.bytes_processed)
            });
            #[cfg(windows)]
            {
                let expected = output.join("data.bin");
                if force {
                    assert_eq!(result.unwrap().as_os_str(), expected.as_os_str());
                } else {
                    assert!(
                        matches!(&result, Err(ChunkerError::DestinationAlreadyExists(path)) if path.as_os_str() == expected.as_os_str())
                    );
                    assert_destination_already_exists(result, &expected);
                }
            }
            #[cfg(unix)]
            folder_error(result.unwrap_err(), ErrorKind::NotFound, &output);
            if cfg!(windows) && force {
                assert_eq!(progress, [3]);
                assert_eq!(read_fixture(&dest), b"NEW");
            } else {
                assert!(progress.is_empty());
                assert_eq!(read_fixture(&dest), b"KEEP");
            }
            assert_eq!(read_fixture(&root.join("neighbor")), b"SAFE");
            assert_eq!(snapshot_dir_entries(&bundle), members);
            assert!(!root.join("missing").try_exists().unwrap());
            assert!(!make_tmp_path(&dest).exists());
            assert_eq!(fs::read_dir(root).unwrap().count(), 3);
        }
    }

    #[test]
    fn non_text_filename_preserves_native_spelling_without_confirmation() {
        #[cfg(windows)]
        let name = {
            use std::os::windows::ffi::OsStringExt;
            std::ffi::OsString::from_wide(&[0xd800])
        };
        #[cfg(unix)]
        let name = {
            use std::os::unix::ffi::OsStringExt;
            std::ffi::OsString::from_vec(vec![0xff, b'\\'])
        };
        let temp = common::make_temp_dir();
        let path = temp.path().join(&name);
        assert!(path.to_str().is_none());
        assert_eq!(chunker_core::merge::merge_confirmation_path(&path), None);

        #[cfg(target_os = "macos")]
        {
            // APFS can reject invalid UTF-8. Probe separately so Merge must still
            // succeed at a fresh path on filesystems that accept this name.
            let probe = temp.path().join("probe");
            fs::create_dir(&probe).unwrap();
            match File::create_new(probe.join(&name)) {
                Ok(_) => {}
                Err(err) if err.raw_os_error() == Some(92) => {
                    write_stderr_marker(
                        "non-text filename: macOS create-new probe rejected 0xff (OS error 92); skipped only the Merge write",
                    );
                    return;
                }
                Err(err) => panic!("unexpected non-text filename probe error: {err}"),
            }
        }

        let bundle = create_bundle_on_disk(temp.path(), "data.bin", b"NEW", BUFFER_SIZE as u64);
        let result = merge_bundle(&bundle, Some(&path), false, None, |_| {}).unwrap();
        assert_eq!(result.as_os_str(), path.as_os_str());
        assert_eq!(read_fixture(&path), b"NEW");
    }

    #[cfg(unix)]
    #[test]
    fn unix_trailing_backslash_is_part_of_the_filename() {
        let temp = common::make_temp_dir();
        let bundle = create_bundle_on_disk(temp.path(), "data.bin", b"NEW", BUFFER_SIZE as u64);
        let path = temp.path().join("file\\");
        let result = merge_bundle(&bundle, Some(&path), false, None, |_| {}).unwrap();
        assert_eq!(result.as_os_str(), path.as_os_str());
        assert_eq!(read_fixture(&path), b"NEW");
        assert!(!temp.path().join("file").try_exists().unwrap());
    }

    #[test]
    fn confirmed_retry_replaces_existing_file() {
        let temp = common::make_temp_dir();
        let bundle = create_bundle_on_disk(temp.path(), "data.bin", b"NEW", BUFFER_SIZE as u64);
        let local = temp.path().join("retry.bin");
        assert!(local.is_absolute());
        fs::write(&local, b"KEEP").unwrap();
        let prepared = chunker_core::merge::merge_confirmation_path(&local).unwrap();
        assert_eq!(prepared, local.to_str().unwrap());
        let result = chunker_core::merge::merge_confirmed_file(
            &bundle,
            Some(Path::new(&prepared)),
            None,
            |_| {},
        )
        .unwrap();
        assert_eq!(result.as_os_str(), local.as_os_str());
        assert_eq!(read_fixture(&local), b"NEW");
    }
}

mod destination {
    use super::*;
    use std::fs;

    type Outcome = Result<PathBuf, ChunkerError>;

    pub(super) fn directory_error(result: Outcome, dest: &Path) {
        let err = result.unwrap_err();
        assert!(
            matches!(&err,ChunkerError::Io(e) if e.kind()==ErrorKind::IsADirectory),
            "{err:?}"
        );
        assert_eq!(
            err.to_string(),
            format!(
                "I/O error: Merge destination is a directory: {}. Choose another output file or folder.",
                dest.display()
            )
        );
    }

    fn native_error(result: Outcome, expected: &std::io::Error) {
        let err = result.unwrap_err();
        let ChunkerError::Io(ref io) = err else {
            panic!("{err:?}")
        };
        assert_eq!(io.kind(), expected.kind());
        assert_eq!(io.raw_os_error(), expected.raw_os_error());
        assert_eq!(err.to_string(), format!("I/O error: {expected}"));
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Mode {
        Select,
        Force,
        Confirmed,
    }
    use Mode::*;

    fn run(
        mode: Mode,
        bundle: &Path,
        dest: &Path,
        token: Option<&Arc<AtomicBool>>,
        progress: impl FnMut(chunker_core::ProgressEvent),
    ) -> Outcome {
        match mode {
            Select | Force => merge_bundle(bundle, dest.parent(), mode == Force, token, progress),
            Confirmed => {
                chunker_core::merge::merge_confirmed_file(bundle, Some(dest), token, progress)
            }
        }
    }

    #[test]
    fn final_directory() {
        for data in [vec![], vec![42; BUFFER_SIZE + 5]] {
            let temp = common::make_temp_dir();
            let root = temp.path();
            let bundle = create_bundle_on_disk(root, "data.bin", &data, BUFFER_SIZE as u64);
            let dest = root.join("data.bin");
            fs::create_dir(&dest).unwrap();
            fs::write(root.join("neighbor"), b"SAFE").unwrap();
            let members = snapshot_dir_entries(&bundle);
            let before = snapshot_dir_entries(root);
            for occupied in [false, true] {
                if occupied {
                    fs::write(dest.join("data.bin"), b"KEEP").unwrap();
                }
                let children = snapshot_dir_entries(&dest);
                for output in [None, Some(root)] {
                    for force in [false, true] {
                        directory_error(
                            merge_bundle(&bundle, output, force, None, |_| {
                                panic!("unexpected progress")
                            }),
                            &dest,
                        );
                        assert_eq!(snapshot_dir_entries(root), before);
                        assert_eq!(snapshot_dir_entries(&dest), children);
                        assert_eq!(snapshot_dir_entries(&bundle), members);
                    }
                }
            }
        }
    }

    #[test]
    fn early_before_temp_and_chunk() {
        for occupied_tmp in [true, false] {
            let temp = common::make_temp_dir();
            let root = temp.path();
            let bundle = create_bundle_on_disk(root, "data.bin", b"NEW", BUFFER_SIZE as u64);
            let dest = root.join("data.bin");
            let tmp = make_tmp_path(&dest);
            let chunk = bundle.join("part-0000.chk");
            if occupied_tmp {
                fs::write(&tmp, b"TEMP").unwrap();
            } else {
                fs::remove_file(&chunk).unwrap();
            }
            let control = merge_bundle(&bundle, None, true, None, |_| panic!("payload"));
            if occupied_tmp {
                let err = control.unwrap_err();
                assert!(matches!(&err,ChunkerError::Io(e) if e.kind()==ErrorKind::AlreadyExists));
                assert_eq!(
                    err.to_string(),
                    format!(
                        "I/O error: Temporary file already exists: {}. If it is a leftover from an earlier run, remove it and retry.",
                        tmp.display()
                    )
                );
            } else {
                native_error(control, &File::open(&chunk).unwrap_err());
            }
            fs::create_dir(&dest).unwrap();
            for mode in [Force, Select, Confirmed] {
                directory_error(
                    run(mode, &bundle, &dest, None, |_| panic!("payload")),
                    &dest,
                );
                assert_eq!(fs::read_dir(&dest).unwrap().count(), 0);
                if occupied_tmp {
                    assert_eq!(read_fixture(&tmp), b"TEMP");
                } else {
                    assert!(!tmp.exists());
                }
            }
        }
    }

    fn late_folder(mode: Mode, cancel: bool) {
        let temp = common::make_temp_dir();
        let root = temp.path();
        let bundle = create_bundle_on_disk(root, "data.bin", b"NEW", BUFFER_SIZE as u64);
        let dest = root.join("data.bin");
        let child = dest.join("data.bin");
        let token = Arc::new(AtomicBool::new(false));
        let mut events = Vec::new();
        let result = run(mode, &bundle, &dest, Some(&token), |event| {
            assert!(make_tmp_path(&dest).is_file());
            events.push((event.current_chunk, event.bytes_processed));
            fs::create_dir(&dest).unwrap();
            fs::write(&child, b"KEEP").unwrap();
            token.store(cancel, Ordering::Release);
        });
        assert_eq!(events, [(0, 3)]);
        directory_error(result, &dest);
        assert_eq!(read_fixture(&child), b"KEEP");
        assert!(!make_tmp_path(&dest).exists());
    }

    #[test]
    fn late_selected() {
        late_folder(Select, false);
    }
    #[test]
    fn late_forced() {
        late_folder(Force, false);
    }
    #[test]
    fn late_confirmed() {
        late_folder(Confirmed, false);
    }
    #[test]
    fn late_before_cancel() {
        for mode in [Select, Force, Confirmed] {
            late_folder(mode, true);
        }
    }

    fn folder_redirect(make: impl Fn(&Path, &Path)) {
        for late in [false, true] {
            for mode in [Select, Force, Confirmed] {
                let temp = common::make_temp_dir();
                let root = temp.path();
                let bundle = create_bundle_on_disk(root, "data.bin", b"NEW", BUFFER_SIZE as u64);
                let dest = root.join("data.bin");
                let target = root.join("target");
                fs::create_dir(&target).unwrap();
                fs::write(target.join("data.bin"), b"KEEP").unwrap();
                if !late {
                    make(&target, &dest);
                }
                let mut events = 0;
                let result = run(mode, &bundle, &dest, None, |_| {
                    events += 1;
                    if late {
                        make(&target, &dest);
                    }
                });
                assert_eq!(events, usize::from(late));
                directory_error(result, &dest);
                assert!(
                    fs::symlink_metadata(&dest)
                        .unwrap()
                        .file_type()
                        .is_symlink()
                );
                assert_eq!(read_fixture(&dest.join("data.bin")), b"KEEP");
                assert_eq!(fs::read_dir(&target).unwrap().count(), 1);
                assert!(!make_tmp_path(&dest).exists());
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn junction() {
        folder_redirect(create_dir_junction);
    }

    #[test]
    fn directory_link() {
        let temp = common::make_temp_dir();
        if !probe_symlink_kind_1314(temp.path(), "directory_link", create_dir_symlink, true) {
            return;
        }
        folder_redirect(|target, dest| create_dir_symlink(target, dest).unwrap());
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Target {
        File,
        Missing,
        Loop,
        BelowFile,
    }

    fn link_cases(kind: Target) {
        let probe = common::make_temp_dir();
        if !probe_symlink_kind_1314(probe.path(), "link_cases", create_file_symlink, false) {
            return;
        }
        for late in [false, true] {
            for mode in [Select, Force, Confirmed] {
                let temp = common::make_temp_dir();
                let root = temp.path();
                let bundle = create_bundle_on_disk(root, "data.bin", b"NEW", BUFFER_SIZE as u64);
                let dest = root.join("data.bin");
                let file = root.join("original");
                fs::write(&file, b"KEEP").unwrap();
                let target = match kind {
                    Target::File => file.clone(),
                    Target::Missing => root.join("missing"),
                    Target::Loop => dest.clone(),
                    Target::BelowFile => file.join("child"),
                };
                let mut target_error = None;
                let mut insert = || {
                    create_file_symlink(&target, &dest).unwrap();
                    let lookup = fs::metadata(&dest);
                    match kind {
                        Target::File => assert!(lookup.as_ref().unwrap().is_file()),
                        Target::Missing => {
                            assert_eq!(lookup.as_ref().unwrap_err().kind(), ErrorKind::NotFound)
                        }
                        Target::Loop => {
                            assert_ne!(lookup.as_ref().unwrap_err().kind(), ErrorKind::NotFound)
                        }
                        Target::BelowFile => {
                            let k = lookup.as_ref().unwrap_err().kind();
                            assert!(
                                k == ErrorKind::NotADirectory
                                    || (cfg!(windows) && k == ErrorKind::NotFound)
                            );
                            write_stderr_marker(&format!("link below file: {k:?}"));
                        }
                    }
                    target_error = lookup.err().filter(|e| e.kind() != ErrorKind::NotFound);
                };
                if !late {
                    insert();
                }
                let mut events = 0;
                let result = run(mode, &bundle, &dest, None, |_| {
                    events += 1;
                    if late {
                        insert();
                    }
                });
                let replace = mode != Select && target_error.is_none();
                assert_eq!(events, usize::from(late || replace));
                if let Some(expected) = target_error {
                    native_error(result, &expected);
                } else if replace {
                    assert_eq!(result.unwrap().as_os_str(), dest.as_os_str());
                    assert_eq!(read_fixture(&dest), b"NEW");
                } else {
                    assert_destination_already_exists(result, &dest);
                }
                assert_eq!(
                    fs::symlink_metadata(&dest)
                        .unwrap()
                        .file_type()
                        .is_symlink(),
                    !replace
                );
                assert_eq!(read_fixture(&file), b"KEEP");
                assert!(!root.join("missing").exists());
                assert!(!make_tmp_path(&dest).exists());
            }
        }
    }

    #[test]
    fn live_and_broken_links() {
        link_cases(Target::File);
        link_cases(Target::Missing);
    }
    #[test]
    fn link_loop() {
        link_cases(Target::Loop);
    }
    #[test]
    fn link_below_file() {
        link_cases(Target::BelowFile);
    }

    #[test]
    fn confirmed_error_priority() {
        use chunker_core::merge::merge_confirmed_file;
        let temp = common::make_temp_dir();
        let root = temp.path();
        let bundle = create_bundle_on_disk(root, "data.bin", b"NEW", BUFFER_SIZE as u64);
        let manifest = bundle.join("manifest.json");
        let missing = root.join("absent");
        let token = Arc::new(AtomicBool::new(true));
        let check = |bundle: &Path, token| {
            merge_confirmed_file(bundle, None, token, |_| panic!("unexpected progress"))
        };
        let cancelled = check(&missing, Some(&token)).unwrap_err();
        assert!(matches!(cancelled, ChunkerError::Cancelled));
        assert_eq!(cancelled.to_string(), "Operation cancelled by user");
        native_error(
            check(&missing, None),
            &File::open(missing.join("manifest.json")).unwrap_err(),
        );
        let err = check(&manifest, None).unwrap_err();
        assert!(matches!(err, ChunkerError::InvalidArgument(_)));
        assert_eq!(
            err.to_string(),
            format!(
                "Invalid argument: Bundle path must be a directory: {}",
                manifest.display()
            )
        );
        let mut bad = make_manifest("data.bin", b"NEW", BUFFER_SIZE as u64).0;
        bad.version = 99;
        fs::write(&manifest, serde_json::to_vec(&bad).unwrap()).unwrap();
        let err = check(&bundle, None).unwrap_err();
        assert!(matches!(err, ChunkerError::InvalidManifest(_)));
        assert_eq!(
            err.to_string(),
            "Invalid manifest: Unsupported version or hash algorithm"
        );
        bad.version = 1;
        fs::write(&manifest, serde_json::to_vec(&bad).unwrap()).unwrap();
        let err = check(&bundle, None).unwrap_err();
        assert!(matches!(err, ChunkerError::InvalidArgument(_)));
        assert_eq!(
            err.to_string(),
            "Invalid argument: Confirmed Merge requires a non-empty file path."
        );
        assert!(!root.join("data.bin").exists());
        let invalid = missing.join("file").join(".");
        let err =
            merge_confirmed_file(&bundle, Some(&invalid), None, |_| panic!("payload")).unwrap_err();
        assert!(matches!(err, ChunkerError::InvalidArgument(_)));
        assert_eq!(
            err.to_string(),
            format!(
                "Invalid argument: Confirmed Merge requires an absolute file path with a filename: {}",
                invalid.display()
            )
        );
        assert!(!missing.exists());
    }

    #[test]
    fn confirmed_member_before_classification() {
        let temp = common::make_temp_dir();
        let bundle = create_bundle_on_disk(temp.path(), "data.bin", b"NEW", BUFFER_SIZE as u64);
        let chunk = bundle.join("part-0000.chk");
        fs::rename(&chunk, bundle.join("saved")).unwrap();
        fs::create_dir(&chunk).unwrap();
        let result = run(Confirmed, &bundle, &chunk, None, |_| panic!("payload"));
        assert_bundle_member_refusal(result, &chunk);
        assert_eq!(read_fixture(&bundle.join("saved")), b"NEW");
        assert_eq!(fs::read_dir(chunk).unwrap().count(), 0);
    }

    #[test]
    fn confirmed_members_and_aliases() {
        let temp = common::make_temp_dir();
        let root = temp.path();
        let bundle = create_bundle_on_disk(root, "data.bin", b"NEW", BUFFER_SIZE as u64);
        let snapshot = snapshot_bundle_members(&bundle, 1);
        let alias = root.join("alias");
        #[cfg(windows)]
        create_dir_junction(&bundle, &alias);
        #[cfg(unix)]
        create_dir_symlink(&bundle, &alias).unwrap();
        for parent in [&bundle, &alias] {
            for member in ["manifest.json", "part-0000.chk"] {
                let dest = parent.join(member);
                let mut events = 0;
                let result = run(Confirmed, &bundle, &dest, None, |_| events += 1);
                assert_forced_member_refused(result, &dest, events, &snapshot);
            }
        }
    }
}

#[test]
fn test_wrapper_tmp_appending_multiple_dots() {
    let temp = common::make_temp_dir();
    let data = b"multi dot test";
    let bundle = create_bundle_on_disk(temp.path(), "archive.tar.gz", data, 1024 * 1024);

    let dest = temp.path().join("archive.tar.gz");
    let progress_called = Arc::new(AtomicBool::new(false));
    let pc_clone = Arc::clone(&progress_called);
    let tmp_existed = Arc::new(AtomicBool::new(false));
    let te_clone = Arc::clone(&tmp_existed);
    let dest_clone = dest.clone();
    let wrong_tmp = temp.path().join("archive.tar.tmp");
    let res = merge_bundle(&bundle, Some(&dest), false, None, move |_| {
        pc_clone.store(true, Ordering::SeqCst);
        if make_tmp_path(&dest_clone).exists() {
            te_clone.store(true, Ordering::SeqCst);
        }
        assert!(make_tmp_path(&dest_clone).exists());
        assert!(!wrong_tmp.exists());
    })
    .unwrap();
    assert!(progress_called.load(Ordering::SeqCst));
    assert!(tmp_existed.load(Ordering::SeqCst));
    assert_eq!(res, dest);
    assert_eq!(read_fixture(&dest), data);
}

#[test]
fn test_wrapper_missing_chunk() {
    let temp = common::make_temp_dir();
    let data = vec![42u8; 2 * 1024 * 1024];
    let bundle = create_bundle_on_disk(temp.path(), "missing_chunk.bin", &data, 1024 * 1024);

    let chunk1 = bundle.join("part-0001.chk");
    std::fs::remove_file(&chunk1).unwrap();

    let dest = temp.path().join("out.bin");
    let res = merge_bundle(&bundle, Some(&dest), false, None, |_| {});
    match res {
        Err(ChunkerError::Io(err)) => {
            assert_eq!(err.kind(), ErrorKind::NotFound);
        }
        other => panic!("expected Io(NotFound), got {other:?}"),
    }

    assert!(!dest.exists());
    assert!(!make_tmp_path(&dest).exists());
}

#[test]
fn test_wrapper_corrupt_chunk_absent_destination() {
    let temp = common::make_temp_dir();
    let data = vec![42u8; 1024 * 1024];
    let bundle = create_bundle_on_disk(temp.path(), "corrupt.bin", &data, 1024 * 1024);

    let chunk0 = bundle.join("part-0000.chk");
    let mut chunk_bytes = read_fixture(&chunk0);
    chunk_bytes[0] ^= 0xff;
    std::fs::write(&chunk0, &chunk_bytes).unwrap();

    let dest = temp.path().join("out.bin");
    let res = merge_bundle(&bundle, Some(&dest), false, None, |_| {});
    match res {
        Err(ChunkerError::HashMismatch { file, .. }) => {
            assert_eq!(file, "part-0000.chk");
        }
        other => panic!("expected HashMismatch, got {other:?}"),
    }

    assert!(!dest.exists());
    assert!(!make_tmp_path(&dest).exists());
}

#[test]
fn test_wrapper_corrupt_chunk_existing_destination_under_force() {
    let temp = common::make_temp_dir();
    let data = vec![42u8; 1024 * 1024];
    let bundle = create_bundle_on_disk(temp.path(), "corrupt_force.bin", &data, 1024 * 1024);

    let chunk0 = bundle.join("part-0000.chk");
    let mut chunk_bytes = read_fixture(&chunk0);
    chunk_bytes[0] ^= 0xff;
    std::fs::write(&chunk0, &chunk_bytes).unwrap();

    let dest = temp.path().join("out.bin");
    std::fs::write(&dest, b"preserve me!").unwrap();

    let res = merge_bundle(&bundle, Some(&dest), true, None, |_| {});
    match res {
        Err(ChunkerError::HashMismatch { file, .. }) => {
            assert_eq!(file, "part-0000.chk");
        }
        other => panic!("expected HashMismatch, got {other:?}"),
    }

    assert_eq!(read_fixture(&dest), b"preserve me!");
    assert!(!make_tmp_path(&dest).exists());
}

#[test]
fn test_wrapper_mid_merge_cancellation_no_destination() {
    let temp = common::make_temp_dir();
    let data = vec![42u8; 2 * 1024 * 1024];
    let bundle = create_bundle_on_disk(temp.path(), "mid_cancel.bin", &data, 1024 * 1024);

    let dest = temp.path().join("out.bin");
    let cancel_token = Arc::new(AtomicBool::new(false));
    let token_clone = Arc::clone(&cancel_token);

    let res = merge_bundle(
        &bundle,
        Some(&dest),
        false,
        Some(&cancel_token),
        move |_ev| {
            token_clone.store(true, Ordering::SeqCst);
        },
    );

    match res {
        Err(ref err @ ChunkerError::Cancelled) => {
            assert_eq!(err.to_string(), "Operation cancelled by user");
        }
        other => panic!("expected Cancelled, got {other:?}"),
    }

    assert!(!dest.exists());
    assert!(!make_tmp_path(&dest).exists());
}

#[test]
fn test_wrapper_mid_merge_cancellation_with_force_and_existing_dest() {
    let temp = common::make_temp_dir();
    let data = vec![42u8; 2 * 1024 * 1024];
    let bundle = create_bundle_on_disk(temp.path(), "mid_force_cancel.bin", &data, 1024 * 1024);

    let dest = temp.path().join("out.bin");
    std::fs::write(&dest, b"initial file contents").unwrap();

    let cancel_token = Arc::new(AtomicBool::new(false));
    let token_clone = Arc::clone(&cancel_token);

    let res = merge_bundle(
        &bundle,
        Some(&dest),
        true,
        Some(&cancel_token),
        move |_ev| {
            token_clone.store(true, Ordering::SeqCst);
        },
    );

    match res {
        Err(ref err @ ChunkerError::Cancelled) => {
            assert_eq!(err.to_string(), "Operation cancelled by user");
        }
        other => panic!("expected Cancelled, got {other:?}"),
    }

    assert_eq!(read_fixture(&dest), b"initial file contents");
    assert!(!make_tmp_path(&dest).exists());
}

#[test]
fn test_wrapper_final_cancellation_check() {
    let temp = common::make_temp_dir();
    let data = vec![42u8; 100];
    let bundle = create_bundle_on_disk(temp.path(), "final_cancel.bin", &data, 1024 * 1024);

    let dest = temp.path().join("out.bin");
    let cancel_token = Arc::new(AtomicBool::new(false));
    let token_clone = Arc::clone(&cancel_token);

    let res = merge_bundle(
        &bundle,
        Some(&dest),
        false,
        Some(&cancel_token),
        move |_ev| {
            token_clone.store(true, Ordering::SeqCst);
        },
    );

    match res {
        Err(ref err @ ChunkerError::Cancelled) => {
            assert_eq!(err.to_string(), "Operation cancelled by user");
        }
        other => panic!("expected Cancelled, got {other:?}"),
    }

    assert!(!dest.exists());
    assert!(!make_tmp_path(&dest).exists());
}

#[test]
fn test_wrapper_precedence_late_overwrite_over_final_cancellation() {
    let temp = common::make_temp_dir();
    let data = vec![42u8; 100];
    let bundle = create_bundle_on_disk(temp.path(), "precedence.bin", &data, 1024 * 1024);

    let dest = temp.path().join("precedence.bin");
    assert!(!dest.exists());

    let cancel_token = Arc::new(AtomicBool::new(false));
    let token_clone = Arc::clone(&cancel_token);
    let dest_clone = dest.clone();

    let res = merge_bundle(
        &bundle,
        Some(&dest),
        false,
        Some(&cancel_token),
        move |_ev| {
            // Create destination AND set cancel token
            std::fs::write(&dest_clone, b"created before late check").unwrap();
            token_clone.store(true, Ordering::SeqCst);
        },
    );

    match res {
        Err(ref err @ ChunkerError::DestinationAlreadyExists(ref path)) => {
            assert_eq!(path, &dest);
            let expected_msg = format!(
                "Destination already exists: {}. Use --force to overwrite.",
                dest.display()
            );
            assert_eq!(err.to_string(), expected_msg);
        }
        other => panic!("expected DestinationAlreadyExists to win over Cancelled, got {other:?}"),
    }

    assert_eq!(read_fixture(&dest), b"created before late check");
    assert!(!make_tmp_path(&dest).exists());
}

#[test]
fn test_wrapper_tmp_hard_linked_to_dest_corrupt_bundle() {
    let temp = common::make_temp_dir();
    let valid_data = b"correct bundle data";
    let bundle = create_bundle_on_disk(temp.path(), "target.bin", valid_data, 1024 * 1024);

    // Corrupt part-0000.chk by copying valid bytes and changing one byte without changing length
    let chunk_path = bundle.join("part-0000.chk");
    let mut chunk_bytes = read_fixture(&chunk_path);
    chunk_bytes[0] ^= 0xFF;
    std::fs::write(&chunk_path, chunk_bytes).unwrap();

    let dest = temp.path().join("target.bin");
    let original_dest_bytes = b"original destination content that must not be lost";
    std::fs::write(&dest, original_dest_bytes).unwrap();

    let tmp_path = make_tmp_path(&dest);
    if let Err(e) = std::fs::hard_link(&dest, &tmp_path) {
        panic!("Failed to create hard link for test B1: {e}");
    }

    let mut events = 0;
    let res = merge_bundle(&bundle, Some(&dest), true, None, |_| events += 1);

    // Check destination bytes BEFORE checking the error so the first red run shows data loss directly
    assert_eq!(read_fixture(&dest), original_dest_bytes);

    // Expected refusal: ChunkerError::Io, ErrorKind::AlreadyExists, custom display
    match res {
        Err(ref err @ ChunkerError::Io(ref io_err)) => {
            assert_eq!(io_err.kind(), std::io::ErrorKind::AlreadyExists);
            let expected_msg = format!(
                "I/O error: Temporary file already exists: {}. If it is a leftover from an earlier run, remove it and retry.",
                tmp_path.display()
            );
            assert_eq!(err.to_string(), expected_msg);
        }
        other => panic!("expected Io(AlreadyExists), got {other:?}"),
    }

    assert!(tmp_path.exists());
    assert_eq!(read_fixture(&tmp_path), original_dest_bytes);
    assert_eq!(events, 0);
}

#[test]
fn test_wrapper_tmp_hard_linked_to_unrelated_file() {
    let temp = common::make_temp_dir();
    let bundle = create_bundle_on_disk(temp.path(), "dest.bin", b"bundle content", 1024 * 1024);

    let dest = temp.path().join("dest.bin");
    assert!(!dest.exists());

    let file_x = temp.path().join("unrelated_file.txt");
    let original_x_bytes = b"precious unrelated file contents";
    std::fs::write(&file_x, original_x_bytes).unwrap();

    let tmp_path = make_tmp_path(&dest);
    if let Err(e) = std::fs::hard_link(&file_x, &tmp_path) {
        panic!("Failed to create hard link for test B2: {e}");
    }

    let mut events = 0;
    let res = merge_bundle(&bundle, Some(&dest), false, None, |_| events += 1);

    match res {
        Err(ref err @ ChunkerError::Io(ref io_err)) => {
            assert_eq!(io_err.kind(), std::io::ErrorKind::AlreadyExists);
            let expected_msg = format!(
                "I/O error: Temporary file already exists: {}. If it is a leftover from an earlier run, remove it and retry.",
                tmp_path.display()
            );
            assert_eq!(err.to_string(), expected_msg);
        }
        other => panic!("expected Io(AlreadyExists), got {other:?}"),
    }

    assert!(file_x.exists());
    assert_eq!(read_fixture(&file_x), original_x_bytes);
    assert!(tmp_path.exists());
    assert_eq!(read_fixture(&tmp_path), original_x_bytes);
    assert!(!dest.exists());
    assert_eq!(events, 0);
}

#[test]
fn test_wrapper_tmp_stale_regular_file() {
    let temp = common::make_temp_dir();
    let bundle = create_bundle_on_disk(temp.path(), "dest.bin", b"bundle content", 1024 * 1024);

    let dest = temp.path().join("dest.bin");
    assert!(!dest.exists());

    let tmp_path = make_tmp_path(&dest);
    let junk_bytes = b"leftover stale junk bytes in tmp";
    std::fs::write(&tmp_path, junk_bytes).unwrap();

    let mut events = 0;
    let res = merge_bundle(&bundle, Some(&dest), false, None, |_| events += 1);

    match res {
        Err(ref err @ ChunkerError::Io(ref io_err)) => {
            assert_eq!(io_err.kind(), std::io::ErrorKind::AlreadyExists);
            let expected_msg = format!(
                "I/O error: Temporary file already exists: {}. If it is a leftover from an earlier run, remove it and retry.",
                tmp_path.display()
            );
            assert_eq!(err.to_string(), expected_msg);
        }
        other => panic!("expected Io(AlreadyExists), got {other:?}"),
    }

    assert!(tmp_path.exists());
    assert_eq!(read_fixture(&tmp_path), junk_bytes);
    assert!(!dest.exists());
    assert_eq!(events, 0);
}

#[test]
fn test_wrapper_tmp_is_directory() {
    let temp = common::make_temp_dir();

    // Scratch layout probe
    let scratch_dir = temp.path().join("scratch_dir");
    std::fs::create_dir_all(&scratch_dir).unwrap();
    let scratch_res = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&scratch_dir);
    let scratch_err = scratch_res.expect_err("create_new on directory must fail");
    let scratch_kind = scratch_err.kind();
    let scratch_raw = scratch_err.raw_os_error();

    let bundle = create_bundle_on_disk(temp.path(), "dir_tmp.bin", b"bundle content", 1024 * 1024);
    let dest = temp.path().join("dir_tmp.bin");
    let tmp_path = make_tmp_path(&dest);
    std::fs::create_dir_all(&tmp_path).unwrap();
    let marker_file = tmp_path.join("marker.txt");
    let marker_bytes = b"marker file content inside temp directory";
    std::fs::write(&marker_file, marker_bytes).unwrap();

    let mut events = 0;
    let res = merge_bundle(&bundle, Some(&dest), false, None, |_| events += 1);

    match res {
        Err(ref err @ ChunkerError::Io(ref io_err)) => {
            assert_eq!(io_err.kind(), scratch_kind);
            if scratch_kind == std::io::ErrorKind::AlreadyExists {
                let expected_msg = format!(
                    "I/O error: Temporary file already exists: {}. If it is a leftover from an earlier run, remove it and retry.",
                    tmp_path.display()
                );
                assert_eq!(err.to_string(), expected_msg);
            } else {
                assert_eq!(io_err.raw_os_error(), scratch_raw);
                assert_eq!(err.to_string(), format!("I/O error: {}", scratch_err));
            }
        }
        other => panic!("expected Io({:?}), got {other:?}", scratch_kind),
    }

    assert!(tmp_path.is_dir());
    assert_eq!(read_fixture(&marker_file), marker_bytes);
    assert!(!dest.exists());
    assert_eq!(events, 0);
}

fn create_file_symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        std::os::windows::fs::symlink_file(target, link)
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link)
    }
}

fn is_symlink_capability_limit(err: &std::io::Error) -> bool {
    #[cfg(windows)]
    if err.raw_os_error() == Some(1314) {
        return true;
    }
    err.kind() == ErrorKind::Unsupported
}

fn write_stderr_marker(msg: &str) {
    let mut stderr = std::io::stderr().lock();
    writeln!(stderr, "{msg}").unwrap();
}

fn probe_symlink_capability(dir: &Path, test_name: &str) -> bool {
    let probe_target = dir.join("symlink-probe-target.bin");
    let probe_link = dir.join("symlink-probe-link.bin");
    match create_file_symlink(&probe_target, &probe_link) {
        Ok(()) => {
            std::fs::remove_file(&probe_link).expect("probe symlink cleanup must succeed");
            true
        }
        Err(err) if is_symlink_capability_limit(&err) => {
            write_stderr_marker(&format!("{test_name}: skipped ({err})"));
            false
        }
        Err(err) => panic!("{test_name}: unexpected symlink probe failure: {err}"),
    }
}

fn assert_destination_already_exists(res: Result<PathBuf, ChunkerError>, dest: &Path) {
    match res {
        Err(ref err @ ChunkerError::DestinationAlreadyExists(ref path)) => {
            assert_eq!(path, dest);
            let expected_msg = format!(
                "Destination already exists: {}. Use --force to overwrite.",
                dest.display()
            );
            assert_eq!(err.to_string(), expected_msg);
        }
        other => panic!("expected DestinationAlreadyExists, got {other:?}"),
    }
}

#[test]
fn test_wrapper_early_dangling_symlink_without_force() {
    const TEST_NAME: &str = "test_wrapper_early_dangling_symlink_without_force";
    let temp = common::make_temp_dir();
    if !probe_symlink_capability(temp.path(), TEST_NAME) {
        return;
    }

    let bundle = create_bundle_on_disk(
        temp.path(),
        "s1.bin",
        b"merged dangling symlink data",
        1024 * 1024,
    );
    let missing_target = temp.path().join("missing-target-s1.bin");
    assert_eq!(
        std::fs::symlink_metadata(&missing_target)
            .unwrap_err()
            .kind(),
        ErrorKind::NotFound
    );

    let dest = temp.path().join("dest-s1.bin");
    create_file_symlink(&missing_target, &dest)
        .expect("dangling symlink fixture creation must succeed");

    let mut events = 0usize;
    let res = merge_bundle(&bundle, Some(&dest), false, None, |_| {
        events += 1;
        assert!(events <= 16, "progress callback call limit exceeded");
    });

    assert_destination_already_exists(res, &dest);
    assert_eq!(events, 0);

    let dest_meta = std::fs::symlink_metadata(&dest).unwrap();
    assert!(dest_meta.file_type().is_symlink());
    assert_eq!(std::fs::read_link(&dest).unwrap(), missing_target);
    assert_eq!(
        std::fs::symlink_metadata(&missing_target)
            .unwrap_err()
            .kind(),
        ErrorKind::NotFound
    );
    assert_eq!(
        std::fs::symlink_metadata(make_tmp_path(&dest))
            .unwrap_err()
            .kind(),
        ErrorKind::NotFound
    );

    write_stderr_marker(&format!("{TEST_NAME}: completed"));
}

#[test]
fn test_wrapper_late_dangling_symlink_without_force() {
    const TEST_NAME: &str = "test_wrapper_late_dangling_symlink_without_force";
    let temp = common::make_temp_dir();
    if !probe_symlink_capability(temp.path(), TEST_NAME) {
        return;
    }

    let bundle = create_bundle_on_disk(
        temp.path(),
        "s2.bin",
        b"merged late dangling symlink data",
        1024 * 1024,
    );
    let missing_target = temp.path().join("missing-target-s2.bin");
    assert_eq!(
        std::fs::symlink_metadata(&missing_target)
            .unwrap_err()
            .kind(),
        ErrorKind::NotFound
    );

    let dest = temp.path().join("dest-s2.bin");
    assert_eq!(
        std::fs::symlink_metadata(&dest).unwrap_err().kind(),
        ErrorKind::NotFound
    );

    let mut events = 0usize;
    let mut created_link = false;
    let res = merge_bundle(&bundle, Some(&dest), false, None, |_| {
        events += 1;
        assert!(events <= 16, "progress callback call limit exceeded");
        if events == 1 {
            create_file_symlink(&missing_target, &dest)
                .expect("late dangling symlink creation must succeed");
            created_link = true;
        }
    });

    assert!(
        created_link,
        "first progress callback did not create the dangling symlink"
    );
    assert!(events >= 1);
    assert_destination_already_exists(res, &dest);

    let dest_meta = std::fs::symlink_metadata(&dest).unwrap();
    assert!(dest_meta.file_type().is_symlink());
    assert_eq!(std::fs::read_link(&dest).unwrap(), missing_target);
    assert_eq!(
        std::fs::symlink_metadata(&missing_target)
            .unwrap_err()
            .kind(),
        ErrorKind::NotFound
    );
    assert_eq!(
        std::fs::symlink_metadata(make_tmp_path(&dest))
            .unwrap_err()
            .kind(),
        ErrorKind::NotFound
    );

    write_stderr_marker(&format!("{TEST_NAME}: completed"));
}

#[test]
fn test_wrapper_early_live_symlink_without_force() {
    const TEST_NAME: &str = "test_wrapper_early_live_symlink_without_force";
    let temp = common::make_temp_dir();
    if !probe_symlink_capability(temp.path(), TEST_NAME) {
        return;
    }

    let bundle = create_bundle_on_disk(
        temp.path(),
        "s3.bin",
        b"merged live symlink data",
        1024 * 1024,
    );
    let live_target = temp.path().join("live-target-s3.bin");
    let target_bytes = b"preserved live target bytes";
    std::fs::write(&live_target, target_bytes).unwrap();

    let dest = temp.path().join("dest-s3.bin");
    create_file_symlink(&live_target, &dest).expect("live symlink fixture creation must succeed");

    let mut events = 0usize;
    let res = merge_bundle(&bundle, Some(&dest), false, None, |_| {
        events += 1;
        assert!(events <= 16, "progress callback call limit exceeded");
    });

    assert_destination_already_exists(res, &dest);
    assert_eq!(events, 0);

    let dest_meta = std::fs::symlink_metadata(&dest).unwrap();
    assert!(dest_meta.file_type().is_symlink());
    assert_eq!(std::fs::read_link(&dest).unwrap(), live_target);
    assert_eq!(read_fixture(&live_target), target_bytes);
    assert_eq!(
        std::fs::symlink_metadata(make_tmp_path(&dest))
            .unwrap_err()
            .kind(),
        ErrorKind::NotFound
    );

    write_stderr_marker(&format!("{TEST_NAME}: completed"));
}

fn assert_bundle_member_refusal(res: Result<PathBuf, ChunkerError>, member_path: &Path) {
    match res {
        Err(ref err @ ChunkerError::InvalidArgument(_)) => {
            let expected_msg = format!(
                "Invalid argument: Merge output would overwrite a bundle member: {}",
                member_path.display()
            );
            assert_eq!(err.to_string(), expected_msg);
        }
        other => panic!("expected InvalidArgument, got {other:?}"),
    }
}

#[test]
fn test_wrapper_forced_merge_refuses_bundle_manifest() {
    let temp = common::make_temp_dir();
    let data = b"forced merge onto manifest payload";
    let bundle = create_bundle_on_disk(temp.path(), "manifest.json", data, 1024 * 1024);

    let manifest_path = bundle.join("manifest.json");
    let chunk0_path = bundle.join("part-0000.chk");
    let manifest_bytes = read_fixture(&manifest_path);
    let chunk0_bytes = read_fixture(&chunk0_path);

    let mut events = 0usize;
    let res = merge_bundle(&bundle, Some(&bundle), true, None, |_| {
        events += 1;
        assert!(events <= 16, "progress callback call limit exceeded");
    });

    assert_bundle_member_refusal(res, &manifest_path);
    assert_eq!(events, 0);
    assert_eq!(read_fixture(&manifest_path), manifest_bytes);
    assert_eq!(read_fixture(&chunk0_path), chunk0_bytes);
    assert_eq!(
        std::fs::symlink_metadata(make_tmp_path(&manifest_path))
            .unwrap_err()
            .kind(),
        ErrorKind::NotFound
    );
}

#[test]
fn test_wrapper_forced_merge_refuses_listed_chunk() {
    let temp = common::make_temp_dir();
    let data = common::seeded_bytes(404, 1024 * 1024 + 64);
    let bundle = create_bundle_on_disk(temp.path(), "multi.bin", &data, 1024 * 1024);

    let manifest_path = bundle.join("manifest.json");
    let chunk0_path = bundle.join("part-0000.chk");
    let chunk1_path = bundle.join("part-0001.chk");
    let manifest_bytes = read_fixture(&manifest_path);
    let chunk0_bytes = read_fixture(&chunk0_path);
    let chunk1_bytes = read_fixture(&chunk1_path);
    assert_ne!(data.as_slice(), chunk1_bytes.as_slice());

    let mut events = 0usize;
    let res = merge_bundle(&bundle, Some(&chunk1_path), true, None, |_| {
        events += 1;
        assert!(events <= 16, "progress callback call limit exceeded");
    });

    assert_bundle_member_refusal(res, &chunk1_path);
    assert_eq!(events, 0);
    assert_eq!(read_fixture(&manifest_path), manifest_bytes);
    assert_eq!(read_fixture(&chunk0_path), chunk0_bytes);
    assert_eq!(read_fixture(&chunk1_path), chunk1_bytes);
    assert_eq!(
        std::fs::symlink_metadata(make_tmp_path(&chunk1_path))
            .unwrap_err()
            .kind(),
        ErrorKind::NotFound
    );
}

#[test]
fn test_wrapper_forced_merge_refuses_chunk_zero() {
    let temp = common::make_temp_dir();
    let data = common::seeded_bytes(505, 1024 * 1024 + 64);
    let bundle = create_bundle_on_disk(temp.path(), "multi_zero.bin", &data, 1024 * 1024);

    let manifest_path = bundle.join("manifest.json");
    let chunk0_path = bundle.join("part-0000.chk");
    let chunk1_path = bundle.join("part-0001.chk");
    let manifest_bytes = read_fixture(&manifest_path);
    let chunk0_bytes = read_fixture(&chunk0_path);
    let chunk1_bytes = read_fixture(&chunk1_path);
    assert_ne!(data.as_slice(), chunk0_bytes.as_slice());

    let mut events = 0usize;
    let res = merge_bundle(&bundle, Some(&chunk0_path), true, None, |_| {
        events += 1;
        assert!(events <= 16, "progress callback call limit exceeded");
    });

    assert_bundle_member_refusal(res, &chunk0_path);
    assert_eq!(events, 0);
    assert_eq!(read_fixture(&manifest_path), manifest_bytes);
    assert_eq!(read_fixture(&chunk0_path), chunk0_bytes);
    assert_eq!(read_fixture(&chunk1_path), chunk1_bytes);
    assert_eq!(
        std::fs::symlink_metadata(make_tmp_path(&chunk0_path))
            .unwrap_err()
            .kind(),
        ErrorKind::NotFound
    );
}

#[test]
fn test_wrapper_no_force_refuses_bundle_members() {
    let temp = common::make_temp_dir();
    let data = b"no-force bundle member check payload";
    let bundle = create_bundle_on_disk(temp.path(), "noforce.bin", data, 1024 * 1024);

    let manifest_path = bundle.join("manifest.json");
    let chunk0_path = bundle.join("part-0000.chk");
    let manifest_bytes = read_fixture(&manifest_path);
    let chunk0_bytes = read_fixture(&chunk0_path);

    for dest in [&manifest_path, &chunk0_path] {
        let mut events = 0usize;
        let res = merge_bundle(&bundle, Some(dest), false, None, |_| {
            events += 1;
            assert!(events <= 16, "progress callback call limit exceeded");
        });

        assert_destination_already_exists(res, dest);
        assert_eq!(events, 0);
        assert_eq!(read_fixture(&manifest_path), manifest_bytes);
        assert_eq!(read_fixture(&chunk0_path), chunk0_bytes);
        assert_eq!(
            std::fs::symlink_metadata(make_tmp_path(dest))
                .unwrap_err()
                .kind(),
            ErrorKind::NotFound
        );
    }
}

fn create_dir_symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        std::os::windows::fs::symlink_dir(target, link)
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link)
    }
}

fn is_windows_symlink_privilege_limit(err: &std::io::Error) -> bool {
    #[cfg(windows)]
    {
        err.raw_os_error() == Some(1314)
    }
    #[cfg(not(windows))]
    {
        let _ = err;
        false
    }
}

fn probe_symlink_kind_1314(
    dir: &Path,
    test_name: &str,
    make_link: fn(&Path, &Path) -> std::io::Result<()>,
    is_dir_probe: bool,
) -> bool {
    let probe_target = dir.join("probe-symlink-target");
    let probe_link = dir.join("probe-symlink-link");
    if is_dir_probe {
        std::fs::create_dir_all(&probe_target).unwrap();
    } else {
        std::fs::write(&probe_target, b"probe").unwrap();
    }
    let result = match make_link(&probe_target, &probe_link) {
        Ok(()) => {
            if cfg!(windows) && is_dir_probe {
                std::fs::remove_dir(&probe_link).expect("probe dir symlink cleanup must succeed");
            } else {
                std::fs::remove_file(&probe_link).expect("probe file symlink cleanup must succeed");
            }
            true
        }
        Err(err) if is_windows_symlink_privilege_limit(&err) => {
            write_stderr_marker(&format!("{test_name}: skipped ({err})"));
            false
        }
        Err(err) => panic!("{test_name}: unexpected symlink probe failure: {err}"),
    };
    if is_dir_probe {
        std::fs::remove_dir(&probe_target).unwrap();
    } else {
        std::fs::remove_file(&probe_target).unwrap();
    }
    result
}

#[cfg(windows)]
fn create_dir_junction(target: &Path, link: &Path) {
    let out = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .output()
        .expect("failed to execute cmd mklink /J");
    assert!(
        out.status.success(),
        "mklink /J failed: stdout={}, stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn snapshot_bundle_members(bundle: &Path, chunk_count: usize) -> Vec<(PathBuf, Vec<u8>)> {
    let mut entries = Vec::with_capacity(1 + chunk_count);
    let manifest_path = bundle.join("manifest.json");
    entries.push((manifest_path.clone(), read_fixture(&manifest_path)));
    for idx in 0..chunk_count {
        let chunk_path = bundle.join(format!("part-{:04}.chk", idx));
        entries.push((chunk_path.clone(), read_fixture(&chunk_path)));
    }
    entries
}

fn assert_snapshot_unchanged(snapshot: &[(PathBuf, Vec<u8>)]) {
    for (path, expected_bytes) in snapshot {
        assert_eq!(&read_fixture(path), expected_bytes);
    }
}

fn assert_forced_member_refused(
    res: Result<PathBuf, ChunkerError>,
    expected_dest: &Path,
    events: usize,
    snapshot: &[(PathBuf, Vec<u8>)],
) {
    assert_bundle_member_refusal(res, expected_dest);
    assert_eq!(events, 0);
    assert_snapshot_unchanged(snapshot);
    assert_eq!(
        std::fs::symlink_metadata(make_tmp_path(expected_dest))
            .unwrap_err()
            .kind(),
        ErrorKind::NotFound
    );
}

fn assert_forced_merge_allowed(
    bundle_to_verify: &Path,
    res: Result<PathBuf, ChunkerError>,
    expected_dest: &Path,
    expected_data: &[u8],
    snapshot: &[(PathBuf, Vec<u8>)],
) {
    let returned = res.expect("allowed forced merge must succeed");
    assert_eq!(returned, expected_dest);
    let meta = std::fs::symlink_metadata(expected_dest).unwrap();
    assert!(meta.is_file());
    assert!(!meta.file_type().is_symlink());
    assert_eq!(read_fixture(expected_dest), expected_data);
    assert_snapshot_unchanged(snapshot);
    assert_eq!(
        std::fs::symlink_metadata(make_tmp_path(expected_dest))
            .unwrap_err()
            .kind(),
        ErrorKind::NotFound
    );
    verify_bundle(bundle_to_verify, None, |_| {}).unwrap();
}

fn directory_has_exact_entry_name(dir: &Path, target_name: &str) -> bool {
    for entry in std::fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        if entry.file_name().to_os_string() == target_name {
            return true;
        }
    }
    false
}

#[test]
fn test_wrapper_forced_merge_refuses_relative_or_canonical_spelling() {
    let temp = common::make_temp_dir();

    // Listed chunk via alternate bundle spelling (canonical verbatim path vs standard path)
    let chunk_data = common::seeded_bytes(601, 1024 * 1024 + 64);
    let chunk_bundle = create_bundle_on_disk(temp.path(), "alt.bin", &chunk_data, 1024 * 1024);
    let chunk_snap = snapshot_bundle_members(&chunk_bundle, 2);
    let chunk0_path = chunk_bundle.join("part-0000.chk");
    let canonical_chunk_bundle = std::fs::canonicalize(&chunk_bundle).unwrap();
    let mut events = 0usize;
    let res = merge_bundle(
        &canonical_chunk_bundle,
        Some(&chunk0_path),
        true,
        None,
        |_| {
            events += 1;
            assert!(events <= 16, "progress callback call limit exceeded");
        },
    );
    assert_forced_member_refused(res, &chunk0_path, events, &chunk_snap);

    // Manifest via alternate destination spelling
    let manifest_data = b"alt manifest payload";
    let manifest_bundle =
        create_bundle_on_disk(temp.path(), "manifest.json", manifest_data, 1024 * 1024);
    let manifest_snap = snapshot_bundle_members(&manifest_bundle, 1);
    let canonical_manifest = std::fs::canonicalize(manifest_bundle.join("manifest.json")).unwrap();
    let mut m_events = 0usize;
    let m_res = merge_bundle(
        &manifest_bundle,
        Some(&canonical_manifest),
        true,
        None,
        |_| {
            m_events += 1;
            assert!(m_events <= 16, "progress callback call limit exceeded");
        },
    );
    assert_forced_member_refused(m_res, &canonical_manifest, m_events, &manifest_snap);
}

#[test]
fn test_wrapper_forced_merge_refuses_relative_path_via_child_process() {
    const TEST_NAME: &str = "test_wrapper_forced_merge_refuses_relative_path_via_child_process";

    if std::env::var_os("CHUNKER_REL_CHILD").is_some() {
        let rel_cwd = std::env::current_dir().unwrap();
        let rel_chunk_data = common::seeded_bytes(6010, 1024 * 1024 + 64);
        let abs_chunk_bundle =
            create_bundle_on_disk(&rel_cwd, "rel_child.bin", &rel_chunk_data, 1024 * 1024);
        let rel_chunk_snap = snapshot_bundle_members(&abs_chunk_bundle, 2);
        let rel_chunk_bundle = PathBuf::from("rel_child.bin.chunks");
        let rel_chunk0 = rel_chunk_bundle.join("part-0000.chk");
        let abs_chunk0 = abs_chunk_bundle.join("part-0000.chk");
        assert!(rel_chunk_bundle.is_relative());
        assert!(rel_chunk0.is_relative());

        for (b, d) in [
            (rel_chunk_bundle.as_path(), abs_chunk0.as_path()),
            (abs_chunk_bundle.as_path(), rel_chunk0.as_path()),
            (rel_chunk_bundle.as_path(), rel_chunk0.as_path()),
        ] {
            let mut r_events = 0usize;
            let r_res = merge_bundle(b, Some(d), true, None, |_| {
                r_events += 1;
                assert!(r_events <= 16, "progress callback call limit exceeded");
            });
            assert_forced_member_refused(r_res, d, r_events, &rel_chunk_snap);
        }

        let abs_manifest_bundle = create_bundle_on_disk(
            &rel_cwd,
            "manifest.json",
            b"rel child manifest",
            1024 * 1024,
        );
        let rel_manifest_snap = snapshot_bundle_members(&abs_manifest_bundle, 1);
        let rel_manifest_bundle = PathBuf::from("manifest.json.chunks");
        let rel_manifest = rel_manifest_bundle.join("manifest.json");
        assert!(rel_manifest_bundle.is_relative());
        assert!(rel_manifest.is_relative());

        let mut rm_events = 0usize;
        let rm_res = merge_bundle(
            &abs_manifest_bundle,
            Some(&rel_manifest),
            true,
            None,
            |_| {
                rm_events += 1;
                assert!(rm_events <= 16, "progress callback call limit exceeded");
            },
        );
        assert_forced_member_refused(rm_res, &rel_manifest, rm_events, &rel_manifest_snap);

        write_stderr_marker(&format!("{TEST_NAME}: child completed"));
        return;
    }

    let child_temp = common::make_temp_dir();
    let exe = std::env::current_exe().expect("current_exe must resolve for relative-path child");
    let child_out = std::process::Command::new(exe)
        .current_dir(child_temp.path())
        .env("CHUNKER_REL_CHILD", "1")
        .args(["--exact", TEST_NAME, "--nocapture"])
        .output()
        .expect("spawning relative-path child process must succeed");
    let child_stderr = String::from_utf8_lossy(&child_out.stderr);
    let expected_child_marker = format!("{TEST_NAME}: child completed");
    assert!(
        child_out.status.success(),
        "relative-path child process failed (status={:?}):\nstdout:\n{}\nstderr:\n{}",
        child_out.status.code(),
        String::from_utf8_lossy(&child_out.stdout),
        child_stderr
    );
    assert!(
        child_stderr.contains(&expected_child_marker),
        "missing child completion marker `{expected_child_marker}` in stderr:\n{child_stderr}"
    );
    write_stderr_marker(&format!("{TEST_NAME}: completed"));
}

#[test]
fn test_wrapper_forced_merge_refuses_parent_traversal_member() {
    let temp = common::make_temp_dir();

    // Listed chunk selected through an existing child directory + ".."
    let chunk_data = common::seeded_bytes(602, 1024 * 1024 + 64);
    let chunk_bundle = create_bundle_on_disk(temp.path(), "dotdot.bin", &chunk_data, 1024 * 1024);
    let child_dir = chunk_bundle.join("child");
    std::fs::create_dir_all(&child_dir).unwrap();
    let chunk_snap = snapshot_bundle_members(&chunk_bundle, 2);
    let traversed_chunk0 = child_dir.join("..").join("part-0000.chk");

    let mut events = 0usize;
    let res = merge_bundle(&chunk_bundle, Some(&traversed_chunk0), true, None, |_| {
        events += 1;
        assert!(events <= 16, "progress callback call limit exceeded");
    });
    assert_forced_member_refused(res, &traversed_chunk0, events, &chunk_snap);

    // Manifest selected through explicit directory ending with "child/.."
    let manifest_data = b"dotdot manifest payload";
    let manifest_bundle =
        create_bundle_on_disk(temp.path(), "manifest.json", manifest_data, 1024 * 1024);
    let m_child_dir = manifest_bundle.join("child");
    std::fs::create_dir_all(&m_child_dir).unwrap();
    let manifest_snap = snapshot_bundle_members(&manifest_bundle, 1);
    let traversed_bundle_dir = m_child_dir.join("..");
    let resolved_manifest = traversed_bundle_dir.join("manifest.json");

    let mut m_events = 0usize;
    let m_res = merge_bundle(
        &manifest_bundle,
        Some(&traversed_bundle_dir),
        true,
        None,
        |_| {
            m_events += 1;
            assert!(m_events <= 16, "progress callback call limit exceeded");
        },
    );
    assert_forced_member_refused(m_res, &resolved_manifest, m_events, &manifest_snap);
}

#[test]
fn test_wrapper_forced_merge_refuses_case_variant_member() {
    const TEST_NAME: &str = "test_wrapper_forced_merge_refuses_case_variant_member";
    let temp = common::make_temp_dir();

    let data = common::seeded_bytes(603, 1024 * 1024 + 64);
    let bundle = create_bundle_on_disk(temp.path(), "case.bin", &data, 1024 * 1024);
    let upper_manifest = bundle.join("MANIFEST.JSON");
    match std::fs::symlink_metadata(&upper_manifest) {
        Ok(_) => {
            assert!(!directory_has_exact_entry_name(&bundle, "MANIFEST.JSON"));
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {
            write_stderr_marker(&format!(
                "{TEST_NAME}: skipped (case-insensitive alias lookup unavailable on this filesystem)"
            ));
            return;
        }
        Err(err) => panic!("{TEST_NAME}: unexpected case probe error: {err}"),
    }

    let snap = snapshot_bundle_members(&bundle, 2);
    let mut events = 0usize;
    let res = merge_bundle(&bundle, Some(&upper_manifest), true, None, |_| {
        events += 1;
        assert!(events <= 16, "progress callback call limit exceeded");
    });
    assert_forced_member_refused(res, &upper_manifest, events, &snap);

    let upper_chunk0 = bundle.join("PART-0000.CHK");
    assert!(std::fs::symlink_metadata(&upper_chunk0).is_ok());
    assert!(!directory_has_exact_entry_name(&bundle, "PART-0000.CHK"));
    let mut c_events = 0usize;
    let c_res = merge_bundle(&bundle, Some(&upper_chunk0), true, None, |_| {
        c_events += 1;
        assert!(c_events <= 16, "progress callback call limit exceeded");
    });
    assert_forced_member_refused(c_res, &upper_chunk0, c_events, &snap);

    write_stderr_marker(&format!("{TEST_NAME}: completed"));
}

#[test]
fn test_wrapper_forced_merge_refuses_dir_symlink_parent() {
    const TEST_NAME: &str = "test_wrapper_forced_merge_refuses_dir_symlink_parent";
    let temp = common::make_temp_dir();
    if !probe_symlink_kind_1314(temp.path(), TEST_NAME, create_dir_symlink, true) {
        return;
    }

    // Listed chunk via directory symlink parent
    let chunk_data = common::seeded_bytes(604, 1024 * 1024 + 64);
    let chunk_bundle =
        create_bundle_on_disk(temp.path(), "dirsym_chunk.bin", &chunk_data, 1024 * 1024);
    let chunk_snap = snapshot_bundle_members(&chunk_bundle, 2);
    let link_to_chunk_bundle = temp.path().join("link_chunk_bundle");
    create_dir_symlink(&chunk_bundle, &link_to_chunk_bundle)
        .expect("directory symlink creation must succeed after probe");
    let linked_chunk0 = link_to_chunk_bundle.join("part-0000.chk");

    let mut events = 0usize;
    let res = merge_bundle(&chunk_bundle, Some(&linked_chunk0), true, None, |_| {
        events += 1;
        assert!(events <= 16, "progress callback call limit exceeded");
    });
    assert_forced_member_refused(res, &linked_chunk0, events, &chunk_snap);

    // Manifest via directory symlink parent
    let manifest_bundle = create_bundle_on_disk(
        temp.path(),
        "manifest.json",
        b"dir symlink manifest",
        1024 * 1024,
    );
    let manifest_snap = snapshot_bundle_members(&manifest_bundle, 1);
    let link_to_manifest_bundle = temp.path().join("link_manifest_bundle");
    create_dir_symlink(&manifest_bundle, &link_to_manifest_bundle)
        .expect("directory symlink creation must succeed after probe");
    let linked_manifest = link_to_manifest_bundle.join("manifest.json");

    let mut m_events = 0usize;
    let m_res = merge_bundle(
        &manifest_bundle,
        Some(&link_to_manifest_bundle),
        true,
        None,
        |_| {
            m_events += 1;
            assert!(m_events <= 16, "progress callback call limit exceeded");
        },
    );
    assert_forced_member_refused(m_res, &linked_manifest, m_events, &manifest_snap);

    write_stderr_marker(&format!("{TEST_NAME}: completed"));
}

#[cfg(windows)]
#[test]
fn test_wrapper_forced_merge_refuses_junction_parent() {
    const TEST_NAME: &str = "test_wrapper_forced_merge_refuses_junction_parent";
    let temp = common::make_temp_dir();

    let chunk_data = common::seeded_bytes(605, 1024 * 1024 + 64);
    let chunk_bundle =
        create_bundle_on_disk(temp.path(), "junc_chunk.bin", &chunk_data, 1024 * 1024);
    let chunk_snap = snapshot_bundle_members(&chunk_bundle, 2);
    let junc_chunk_bundle = temp.path().join("junc_chunk_bundle");
    create_dir_junction(&chunk_bundle, &junc_chunk_bundle);
    let linked_chunk0 = junc_chunk_bundle.join("part-0000.chk");

    let mut events = 0usize;
    let res = merge_bundle(&chunk_bundle, Some(&linked_chunk0), true, None, |_| {
        events += 1;
        assert!(events <= 16, "progress callback call limit exceeded");
    });
    assert_forced_member_refused(res, &linked_chunk0, events, &chunk_snap);

    let manifest_bundle = create_bundle_on_disk(
        temp.path(),
        "manifest.json",
        b"junction manifest",
        1024 * 1024,
    );
    let manifest_snap = snapshot_bundle_members(&manifest_bundle, 1);
    let junc_manifest_bundle = temp.path().join("junc_manifest_bundle");
    create_dir_junction(&manifest_bundle, &junc_manifest_bundle);
    let linked_manifest = junc_manifest_bundle.join("manifest.json");

    let mut m_events = 0usize;
    let m_res = merge_bundle(
        &manifest_bundle,
        Some(&junc_manifest_bundle),
        true,
        None,
        |_| {
            m_events += 1;
            assert!(m_events <= 16, "progress callback call limit exceeded");
        },
    );
    assert_forced_member_refused(m_res, &linked_manifest, m_events, &manifest_snap);

    write_stderr_marker(&format!("{TEST_NAME}: completed"));
}

#[test]
fn test_wrapper_forced_merge_refuses_listed_chunk_when_outside_hard_link_exists() {
    let temp = common::make_temp_dir();
    let data = common::seeded_bytes(606, 1024 * 1024 + 64);
    let bundle = create_bundle_on_disk(temp.path(), "hl_refuse.bin", &data, 1024 * 1024);

    let chunk0_path = bundle.join("part-0000.chk");
    let outside_dir = temp.path().join("outside");
    std::fs::create_dir_all(&outside_dir).unwrap();
    let outside_copy = outside_dir.join("chunk-copy.chk");
    std::fs::hard_link(&chunk0_path, &outside_copy).unwrap();

    let mut snap = snapshot_bundle_members(&bundle, 2);
    snap.push((outside_copy.clone(), read_fixture(&outside_copy)));

    let mut events = 0usize;
    let res = merge_bundle(&bundle, Some(&chunk0_path), true, None, |_| {
        events += 1;
        assert!(events <= 16, "progress callback call limit exceeded");
    });
    assert_forced_member_refused(res, &chunk0_path, events, &snap);
}

#[test]
fn test_wrapper_forced_merge_allows_dir_symlink_to_different_folder() {
    const TEST_NAME: &str = "test_wrapper_forced_merge_allows_dir_symlink_to_different_folder";
    let temp = common::make_temp_dir();
    if !probe_symlink_kind_1314(temp.path(), TEST_NAME, create_dir_symlink, true) {
        return;
    }

    let data = common::seeded_bytes(607, 1024 * 1024 + 64);
    let real_bundle = create_bundle_on_disk(temp.path(), "allow_sym.bin", &data, 1024 * 1024);
    let snap = snapshot_bundle_members(&real_bundle, 2);
    let bundle_link = temp.path().join("bundle_dir_link");
    create_dir_symlink(&real_bundle, &bundle_link)
        .expect("bundle directory symlink must succeed after probe");

    let real_out = temp.path().join("real_out_dir");
    std::fs::create_dir_all(&real_out).unwrap();
    let real_dest_file = real_out.join("existing.bin");
    std::fs::write(&real_dest_file, b"previous outside bytes").unwrap();
    let out_link = temp.path().join("out_dir_link");
    create_dir_symlink(&real_out, &out_link)
        .expect("output directory symlink must succeed after probe");
    let dest = out_link.join("existing.bin");

    let res = merge_bundle(&bundle_link, Some(&dest), true, None, |_| {});
    assert_forced_merge_allowed(&real_bundle, res, &dest, &data, &snap);
    assert_eq!(read_fixture(&real_dest_file), data);

    write_stderr_marker(&format!("{TEST_NAME}: completed"));
}

#[cfg(windows)]
#[test]
fn test_wrapper_forced_merge_allows_junction_to_different_folder() {
    const TEST_NAME: &str = "test_wrapper_forced_merge_allows_junction_to_different_folder";
    let temp = common::make_temp_dir();

    let data = common::seeded_bytes(608, 1024 * 1024 + 64);
    let real_bundle = create_bundle_on_disk(temp.path(), "allow_junc.bin", &data, 1024 * 1024);
    let snap = snapshot_bundle_members(&real_bundle, 2);
    let bundle_junc = temp.path().join("bundle_dir_junc");
    create_dir_junction(&real_bundle, &bundle_junc);

    let real_out = temp.path().join("real_out_junc");
    std::fs::create_dir_all(&real_out).unwrap();
    let real_dest_file = real_out.join("existing.bin");
    std::fs::write(&real_dest_file, b"previous junction outside bytes").unwrap();
    let out_junc = temp.path().join("out_dir_junc");
    create_dir_junction(&real_out, &out_junc);
    let dest = out_junc.join("existing.bin");

    let res = merge_bundle(&bundle_junc, Some(&dest), true, None, |_| {});
    assert_forced_merge_allowed(&real_bundle, res, &dest, &data, &snap);
    assert_eq!(read_fixture(&real_dest_file), data);

    write_stderr_marker(&format!("{TEST_NAME}: completed"));
}

#[test]
fn test_wrapper_forced_merge_allows_outside_final_file_symlink_to_member() {
    const TEST_NAME: &str = "test_wrapper_forced_merge_allows_outside_final_file_symlink_to_member";
    let temp = common::make_temp_dir();
    if !probe_symlink_kind_1314(temp.path(), TEST_NAME, create_file_symlink, false) {
        return;
    }

    let data = common::seeded_bytes(609, 1024 * 1024 + 64);
    let bundle = create_bundle_on_disk(temp.path(), "final_sym.bin", &data, 1024 * 1024);
    let snap = snapshot_bundle_members(&bundle, 2);

    let outside_dir = temp.path().join("outside");
    std::fs::create_dir_all(&outside_dir).unwrap();

    let link_to_manifest = outside_dir.join("sym-to-manifest.json");
    create_file_symlink(&bundle.join("manifest.json"), &link_to_manifest)
        .expect("file symlink to manifest must succeed after probe");
    let m_res = merge_bundle(&bundle, Some(&link_to_manifest), true, None, |_| {});
    assert_forced_merge_allowed(&bundle, m_res, &link_to_manifest, &data, &snap);

    let link_to_chunk0 = outside_dir.join("sym-to-chunk0.chk");
    create_file_symlink(&bundle.join("part-0000.chk"), &link_to_chunk0)
        .expect("file symlink to chunk must succeed after probe");
    let c_res = merge_bundle(&bundle, Some(&link_to_chunk0), true, None, |_| {});
    assert_forced_merge_allowed(&bundle, c_res, &link_to_chunk0, &data, &snap);

    write_stderr_marker(&format!("{TEST_NAME}: completed"));
}

#[test]
fn test_wrapper_forced_merge_allows_outside_hard_link_to_member() {
    let temp = common::make_temp_dir();
    let data = common::seeded_bytes(610, 1024 * 1024 + 64);
    let bundle = create_bundle_on_disk(temp.path(), "hl_allow_out.bin", &data, 1024 * 1024);
    let snap = snapshot_bundle_members(&bundle, 2);

    let outside_dir = temp.path().join("outside");
    std::fs::create_dir_all(&outside_dir).unwrap();
    let outside_copy = outside_dir.join("chunk-copy.chk");
    std::fs::hard_link(bundle.join("part-0000.chk"), &outside_copy).unwrap();

    let res = merge_bundle(&bundle, Some(&outside_copy), true, None, |_| {});
    assert_forced_merge_allowed(&bundle, res, &outside_copy, &data, &snap);
}

#[test]
fn test_wrapper_forced_merge_allows_same_dir_hard_link_to_member() {
    let temp = common::make_temp_dir();
    let data = common::seeded_bytes(611, 1024 * 1024 + 64);
    let bundle = create_bundle_on_disk(temp.path(), "hl_allow_same.bin", &data, 1024 * 1024);
    let snap = snapshot_bundle_members(&bundle, 2);

    let same_dir_copy = bundle.join("chunk-copy.chk");
    std::fs::hard_link(bundle.join("part-0000.chk"), &same_dir_copy).unwrap();

    let res = merge_bundle(&bundle, Some(&same_dir_copy), true, None, |_| {});
    assert_forced_merge_allowed(&bundle, res, &same_dir_copy, &data, &snap);
}

#[test]
fn test_wrapper_forced_merge_allows_distinct_case_entry_in_case_sensitive_dir() {
    const TEST_NAME: &str =
        "test_wrapper_forced_merge_allows_distinct_case_entry_in_case_sensitive_dir";
    let temp = common::make_temp_dir();
    let data = common::seeded_bytes(612, 1024 * 1024 + 64);
    let bundle = create_bundle_on_disk(temp.path(), "cs_allow.bin", &data, 1024 * 1024);
    let snap = snapshot_bundle_members(&bundle, 2);

    let upper_manifest = bundle.join("MANIFEST.JSON");
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&upper_manifest)
    {
        Ok(mut f) => {
            use std::io::Write as _;
            f.write_all(b"unrelated distinct case entry").unwrap();
            f.flush().unwrap();
        }
        Err(err) if err.kind() == ErrorKind::AlreadyExists => {
            write_stderr_marker(&format!(
                "{TEST_NAME}: skipped (case-sensitive control unavailable on this Windows run)"
            ));
            return;
        }
        Err(err) => panic!("{TEST_NAME}: unexpected case-sensitivity probe error: {err}"),
    }

    assert!(directory_has_exact_entry_name(&bundle, "manifest.json"));
    assert!(directory_has_exact_entry_name(&bundle, "MANIFEST.JSON"));
    assert_snapshot_unchanged(&snap);

    let res = merge_bundle(&bundle, Some(&upper_manifest), true, None, |_| {});
    assert_forced_merge_allowed(&bundle, res, &upper_manifest, &data, &snap);

    write_stderr_marker(&format!("{TEST_NAME}: completed"));
}

#[test]
fn test_wrapper_forced_merge_allows_absent_destination() {
    let temp = common::make_temp_dir();
    let data = common::seeded_bytes(613, 1024 * 1024 + 64);
    let bundle = create_bundle_on_disk(temp.path(), "absent_force.bin", &data, 1024 * 1024);
    let snap = snapshot_bundle_members(&bundle, 2);

    let absent_inside = bundle.join("restored_inside.bin");
    assert_eq!(
        std::fs::symlink_metadata(&absent_inside)
            .unwrap_err()
            .kind(),
        ErrorKind::NotFound
    );
    let in_res = merge_bundle(&bundle, Some(&absent_inside), true, None, |_| {});
    assert_forced_merge_allowed(&bundle, in_res, &absent_inside, &data, &snap);

    let outside_dir = temp.path().join("outside");
    std::fs::create_dir_all(&outside_dir).unwrap();
    let absent_outside = outside_dir.join("restored_outside.bin");
    assert_eq!(
        std::fs::symlink_metadata(&absent_outside)
            .unwrap_err()
            .kind(),
        ErrorKind::NotFound
    );
    let out_res = merge_bundle(&bundle, Some(&absent_outside), true, None, |_| {});
    assert_forced_merge_allowed(&bundle, out_res, &absent_outside, &data, &snap);
}

#[test]
fn test_wrapper_forced_merge_refuses_case_variant_of_symlinked_listed_chunk() {
    const TEST_NAME: &str =
        "test_wrapper_forced_merge_refuses_case_variant_of_symlinked_listed_chunk";
    let temp = common::make_temp_dir();
    if !probe_symlink_kind_1314(temp.path(), TEST_NAME, create_file_symlink, false) {
        return;
    }

    let data = common::seeded_bytes(614, 1024 * 1024 + 64);
    let bundle = create_bundle_on_disk(temp.path(), "sym_member.bin", &data, 1024 * 1024);

    let outside_dir = temp.path().join("outside_chunk_store");
    std::fs::create_dir_all(&outside_dir).unwrap();
    let real_chunk0 = outside_dir.join("real_chunk0.chk");
    let chunk0_path = bundle.join("part-0000.chk");
    std::fs::rename(&chunk0_path, &real_chunk0).unwrap();
    create_file_symlink(&real_chunk0, &chunk0_path)
        .expect("symlinked listed chunk fixture must succeed after probe");

    verify_bundle(&bundle, None, |_| {}).unwrap();

    let upper_chunk0 = bundle.join("PART-0000.CHK");
    match std::fs::symlink_metadata(&upper_chunk0) {
        Ok(meta) => {
            assert!(meta.file_type().is_symlink());
            assert!(!directory_has_exact_entry_name(&bundle, "PART-0000.CHK"));
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {
            write_stderr_marker(&format!(
                "{TEST_NAME}: skipped (case-insensitive alias lookup unavailable on this filesystem)"
            ));
            return;
        }
        Err(err) => panic!("{TEST_NAME}: unexpected case probe error: {err}"),
    }

    let manifest_path = bundle.join("manifest.json");
    let chunk1_path = bundle.join("part-0001.chk");
    let snap = vec![
        (manifest_path.clone(), read_fixture(&manifest_path)),
        (real_chunk0.clone(), read_fixture(&real_chunk0)),
        (chunk1_path.clone(), read_fixture(&chunk1_path)),
    ];

    let mut events = 0usize;
    let res = merge_bundle(&bundle, Some(&upper_chunk0), true, None, |_| {
        events += 1;
        assert!(events <= 16, "progress callback call limit exceeded");
    });

    assert_forced_member_refused(res, &upper_chunk0, events, &snap);
    let link_meta = std::fs::symlink_metadata(&chunk0_path).unwrap();
    assert!(link_meta.file_type().is_symlink());
    assert_eq!(std::fs::read_link(&chunk0_path).unwrap(), real_chunk0);
    verify_bundle(&bundle, None, |_| {}).unwrap();

    write_stderr_marker(&format!("{TEST_NAME}: completed"));
}

#[test]
fn test_wrapper_forced_merge_allows_case_variant_of_unlisted_symlink_to_member() {
    const TEST_NAME: &str =
        "test_wrapper_forced_merge_allows_case_variant_of_unlisted_symlink_to_member";
    let temp = common::make_temp_dir();
    if !probe_symlink_kind_1314(temp.path(), TEST_NAME, create_file_symlink, false) {
        return;
    }

    let data = common::seeded_bytes(615, 1024 * 1024 + 64);
    let bundle = create_bundle_on_disk(temp.path(), "unlisted_sym.bin", &data, 1024 * 1024);
    let snap = snapshot_bundle_members(&bundle, 2);

    let alias_link = bundle.join("alias-link.chk");
    create_file_symlink(&bundle.join("part-0000.chk"), &alias_link)
        .expect("unlisted symlink fixture must succeed after probe");

    let upper_alias = bundle.join("ALIAS-LINK.CHK");
    match std::fs::symlink_metadata(&upper_alias) {
        Ok(meta) => {
            assert!(meta.file_type().is_symlink());
            assert!(!directory_has_exact_entry_name(&bundle, "ALIAS-LINK.CHK"));
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {
            write_stderr_marker(&format!(
                "{TEST_NAME}: skipped (case-insensitive alias lookup unavailable on this filesystem)"
            ));
            return;
        }
        Err(err) => panic!("{TEST_NAME}: unexpected case probe error: {err}"),
    }

    let res = merge_bundle(&bundle, Some(&upper_alias), true, None, |_| {});
    assert_forced_merge_allowed(&bundle, res, &upper_alias, &data, &snap);

    write_stderr_marker(&format!("{TEST_NAME}: completed"));
}

fn read_bytes_via_file(path: &Path) -> Vec<u8> {
    use std::io::Read;
    let mut file = std::fs::File::open(path).expect("open file for reading");
    let mut buf = Vec::new();
    file.read_to_end(&mut buf).expect("read file bytes");
    buf
}

#[cfg(windows)]
fn verbatim_child(dir: &Path, name: &str) -> PathBuf {
    let verbatim_dir = std::fs::canonicalize(dir).expect("canonicalize dir for verbatim path");
    let path = verbatim_dir.join(name);
    assert!(
        path.to_string_lossy().starts_with(r"\\?\"),
        "expected verbatim \\\\?\\ path, got {}",
        path.display()
    );
    path
}

#[cfg(windows)]
fn dir_x_short_name(dir: &Path, long_name: &str) -> Option<String> {
    let output = std::process::Command::new("cmd")
        .args(["/d", "/c", "dir", "/x"])
        .arg(dir)
        .output()
        .expect("run cmd /d /c dir /x");
    assert!(
        output.status.success(),
        "dir /x failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    for line in stdout.lines() {
        let trimmed = line.trim_end();
        let prefix = if let Some(p) = trimmed.strip_suffix(long_name) {
            p
        } else if let Some(pos) = trimmed.find(&format!(" {long_name} [")) {
            &trimmed[..=pos]
        } else {
            continue;
        };
        if !prefix.ends_with(' ') && !prefix.ends_with('\t') {
            continue;
        }
        if let Some(candidate) = prefix.split_whitespace().last() {
            if candidate.contains('~') && !candidate.eq_ignore_ascii_case(long_name) {
                return Some(candidate.to_string());
            }
        }
    }
    None
}

#[cfg(windows)]
struct SymlinkMemberBundle {
    bundle: PathBuf,
    data: Vec<u8>,
    real_target: PathBuf,
    chunk0_bytes: Vec<u8>,
    alias_link: PathBuf,
}

#[cfg(windows)]
fn setup_symlink_member_bundle(
    root: &Path,
    test_name: &str,
    seed: u64,
) -> Option<SymlinkMemberBundle> {
    if !probe_symlink_kind_1314(root, test_name, create_file_symlink, false) {
        return None;
    }

    let data = common::seeded_bytes(seed, 1024 * 1024 + 64);
    let bundle = create_bundle_on_disk(root, "sym_round_b.bin", &data, 1024 * 1024);
    let orig_chunk0 = bundle.join("part-0000.chk");
    let chunk0_bytes = read_bytes_via_file(&orig_chunk0);

    let real_target = root.join("real_chunk0.bin");
    std::fs::write(&real_target, &chunk0_bytes).expect("write real_chunk0.bin");
    std::fs::remove_file(&orig_chunk0).expect("remove original part-0000.chk");
    create_file_symlink(&real_target, &orig_chunk0).expect("create symlink part-0000.chk");

    let alias_link = bundle.join("alias-link.chk");
    create_file_symlink(&real_target, &alias_link).expect("create symlink alias-link.chk");

    verify_bundle(&bundle, None, |_| {}).expect("bundle with symlink chunk 0 must verify");
    Some(SymlinkMemberBundle {
        bundle,
        data,
        real_target,
        chunk0_bytes,
        alias_link,
    })
}

#[cfg(windows)]
#[test]
fn test_wrapper_forced_merge_refuses_trailing_dot_and_space_on_listed_regular_member() {
    const TEST_NAME: &str =
        "test_wrapper_forced_merge_refuses_trailing_dot_and_space_on_listed_regular_member";
    let temp = common::make_temp_dir();
    let data = common::seeded_bytes(701, 1024 * 1024 + 64);
    let bundle = create_bundle_on_disk(temp.path(), "reg_dot_space.bin", &data, 1024 * 1024);
    let snap = snapshot_bundle_members(&bundle, 2);

    for suffix in ["part-0000.chk.", "part-0000.chk "] {
        let dest = bundle.join(suffix);
        let mut events = 0usize;
        let res = merge_bundle(&bundle, Some(&dest), true, None, |_| events += 1);
        assert_forced_member_refused(res, &dest, events, &snap);
        verify_bundle(&bundle, None, |_| {}).expect("bundle must still verify");
    }

    write_stderr_marker(&format!("{TEST_NAME}: completed"));
}

#[cfg(windows)]
#[test]
fn test_wrapper_forced_merge_refuses_trailing_dot_and_space_on_listed_symlink_member() {
    const TEST_NAME: &str =
        "test_wrapper_forced_merge_refuses_trailing_dot_and_space_on_listed_symlink_member";
    let temp = common::make_temp_dir();
    let Some(SymlinkMemberBundle {
        bundle,
        real_target,
        chunk0_bytes,
        ..
    }) = setup_symlink_member_bundle(temp.path(), TEST_NAME, 702)
    else {
        return;
    };
    let snap = snapshot_bundle_members(&bundle, 2);

    for suffix in ["part-0000.chk.", "part-0000.chk "] {
        let dest = bundle.join(suffix);
        let mut events = 0usize;
        let res = merge_bundle(&bundle, Some(&dest), true, None, |_| events += 1);
        assert_forced_member_refused(res, &dest, events, &snap);
        assert!(
            std::fs::symlink_metadata(bundle.join("part-0000.chk"))
                .expect("symlink metadata")
                .file_type()
                .is_symlink(),
            "part-0000.chk must remain a symlink"
        );
        assert_eq!(read_bytes_via_file(&real_target), chunk0_bytes);
        verify_bundle(&bundle, None, |_| {}).expect("bundle must still verify");
    }

    write_stderr_marker(&format!("{TEST_NAME}: completed"));
}

#[cfg(windows)]
#[test]
fn test_wrapper_forced_merge_allows_trailing_dot_and_space_on_unlisted_symlink() {
    const TEST_NAME: &str =
        "test_wrapper_forced_merge_allows_trailing_dot_and_space_on_unlisted_symlink";
    let temp = common::make_temp_dir();
    let Some(SymlinkMemberBundle {
        bundle,
        data,
        real_target,
        chunk0_bytes,
        alias_link,
    }) = setup_symlink_member_bundle(temp.path(), TEST_NAME, 703)
    else {
        return;
    };

    for suffix in ["alias-link.chk.", "alias-link.chk "] {
        if !alias_link.exists() {
            create_file_symlink(&real_target, &alias_link).expect("recreate alias-link.chk");
        }
        let snap = snapshot_bundle_members(&bundle, 2);
        let dest = bundle.join(suffix);
        let res = merge_bundle(&bundle, Some(&dest), true, None, |_| {});
        assert_forced_merge_allowed(&bundle, res, &dest, &data, &snap);
        assert!(
            std::fs::symlink_metadata(bundle.join("part-0000.chk"))
                .expect("symlink metadata")
                .file_type()
                .is_symlink(),
            "listed symlink part-0000.chk must remain a symlink"
        );
        assert_eq!(read_bytes_via_file(&real_target), chunk0_bytes);
        let _ = std::fs::remove_file(&alias_link);
    }

    write_stderr_marker(&format!("{TEST_NAME}: completed"));
}

#[cfg(windows)]
#[test]
fn test_wrapper_forced_merge_allows_verbatim_trailing_dot_and_space_on_listed_regular_member() {
    const TEST_NAME: &str =
        "test_wrapper_forced_merge_allows_verbatim_trailing_dot_and_space_on_listed_regular_member";
    let temp = common::make_temp_dir();
    let data = common::seeded_bytes(704, 1024 * 1024 + 64);
    let bundle = create_bundle_on_disk(temp.path(), "verb_reg.bin", &data, 1024 * 1024);
    let snap = snapshot_bundle_members(&bundle, 2);

    for suffix in ["part-0000.chk.", "part-0000.chk "] {
        let dest = verbatim_child(&bundle, suffix);
        let res = merge_bundle(&bundle, Some(&dest), true, None, |_| {});
        let out = res.unwrap_or_else(|e| panic!("verbatim {suffix:?} should succeed: {e}"));
        assert_eq!(out, dest);
        assert_eq!(read_bytes_via_file(&dest), data);
        assert!(
            std::fs::symlink_metadata(&dest)
                .expect("verbatim entry metadata")
                .is_file()
        );
        for (path, expected_bytes) in &snap {
            let vpath = verbatim_child(
                path.parent().unwrap(),
                &path.file_name().unwrap().to_string_lossy(),
            );
            assert_eq!(read_bytes_via_file(&vpath), *expected_bytes);
        }
        verify_bundle(&bundle, None, |_| {}).expect("bundle must still verify");
    }

    write_stderr_marker(&format!("{TEST_NAME}: completed"));
}

#[cfg(windows)]
#[test]
fn test_wrapper_forced_merge_allows_verbatim_trailing_dot_and_space_on_listed_symlink_member() {
    const TEST_NAME: &str =
        "test_wrapper_forced_merge_allows_verbatim_trailing_dot_and_space_on_listed_symlink_member";
    let temp = common::make_temp_dir();
    let Some(SymlinkMemberBundle {
        bundle,
        data,
        real_target,
        chunk0_bytes,
        ..
    }) = setup_symlink_member_bundle(temp.path(), TEST_NAME, 705)
    else {
        return;
    };
    let snap = snapshot_bundle_members(&bundle, 2);

    for suffix in ["part-0000.chk.", "part-0000.chk "] {
        let dest = verbatim_child(&bundle, suffix);
        let res = merge_bundle(&bundle, Some(&dest), true, None, |_| {});
        let out = res.unwrap_or_else(|e| panic!("verbatim {suffix:?} should succeed: {e}"));
        assert_eq!(out, dest);
        assert_eq!(read_bytes_via_file(&dest), data);
        let v_member = verbatim_child(&bundle, "part-0000.chk");
        assert!(
            std::fs::symlink_metadata(&v_member)
                .expect("verbatim member symlink metadata")
                .file_type()
                .is_symlink(),
            "unsuffixed part-0000.chk must remain a symlink"
        );
        assert_eq!(read_bytes_via_file(&real_target), chunk0_bytes);
        for (path, expected_bytes) in &snap {
            assert_eq!(read_bytes_via_file(path), *expected_bytes);
        }
        verify_bundle(&bundle, None, |_| {}).expect("bundle must still verify");
    }

    write_stderr_marker(&format!("{TEST_NAME}: completed"));
}

#[cfg(windows)]
#[test]
fn test_wrapper_forced_merge_refuses_8dot3_short_name_of_listed_regular_member() {
    const TEST_NAME: &str =
        "test_wrapper_forced_merge_refuses_8dot3_short_name_of_listed_regular_member";
    let temp = common::make_temp_dir();
    let data = common::seeded_bytes(706, 1024 * 1024 + 64);
    let bundle = create_bundle_on_disk(temp.path(), "short_reg.bin", &data, 1024 * 1024);
    let Some(short_name) = dir_x_short_name(&bundle, "part-0000.chk") else {
        write_stderr_marker(&format!(
            "{TEST_NAME}: skipped (8.3 short names unavailable)"
        ));
        return;
    };

    let snap = snapshot_bundle_members(&bundle, 2);
    let dest = bundle.join(&short_name);
    let mut events = 0usize;
    let res = merge_bundle(&bundle, Some(&dest), true, None, |_| events += 1);
    assert_forced_member_refused(res, &dest, events, &snap);
    verify_bundle(&bundle, None, |_| {}).expect("bundle must still verify");

    write_stderr_marker(&format!("{TEST_NAME}: completed"));
}

#[cfg(windows)]
#[test]
fn test_wrapper_forced_merge_refuses_8dot3_short_name_of_listed_symlink_member() {
    const TEST_NAME: &str =
        "test_wrapper_forced_merge_refuses_8dot3_short_name_of_listed_symlink_member";
    let temp = common::make_temp_dir();
    let Some(SymlinkMemberBundle {
        bundle,
        real_target,
        chunk0_bytes,
        ..
    }) = setup_symlink_member_bundle(temp.path(), TEST_NAME, 707)
    else {
        return;
    };
    let Some(short_name) = dir_x_short_name(&bundle, "part-0000.chk") else {
        write_stderr_marker(&format!(
            "{TEST_NAME}: skipped (8.3 short names unavailable)"
        ));
        return;
    };

    let snap = snapshot_bundle_members(&bundle, 2);
    let dest = bundle.join(&short_name);
    let mut events = 0usize;
    let res = merge_bundle(&bundle, Some(&dest), true, None, |_| events += 1);
    assert_forced_member_refused(res, &dest, events, &snap);
    assert!(
        std::fs::symlink_metadata(bundle.join("part-0000.chk"))
            .expect("symlink metadata")
            .file_type()
            .is_symlink(),
        "part-0000.chk must remain a symlink"
    );
    assert_eq!(read_bytes_via_file(&real_target), chunk0_bytes);
    verify_bundle(&bundle, None, |_| {}).expect("bundle must still verify");

    write_stderr_marker(&format!("{TEST_NAME}: completed"));
}

#[cfg(windows)]
#[test]
fn test_wrapper_forced_merge_allows_8dot3_short_name_of_unlisted_symlink() {
    const TEST_NAME: &str = "test_wrapper_forced_merge_allows_8dot3_short_name_of_unlisted_symlink";
    let temp = common::make_temp_dir();
    let Some(SymlinkMemberBundle {
        bundle,
        data,
        real_target,
        chunk0_bytes,
        ..
    }) = setup_symlink_member_bundle(temp.path(), TEST_NAME, 708)
    else {
        return;
    };
    let Some(short_name) = dir_x_short_name(&bundle, "alias-link.chk") else {
        write_stderr_marker(&format!(
            "{TEST_NAME}: skipped (8.3 short names unavailable)"
        ));
        return;
    };

    let snap = snapshot_bundle_members(&bundle, 2);
    let dest = bundle.join(&short_name);
    let res = merge_bundle(&bundle, Some(&dest), true, None, |_| {});
    assert_forced_merge_allowed(&bundle, res, &dest, &data, &snap);
    assert!(
        std::fs::symlink_metadata(bundle.join("part-0000.chk"))
            .expect("symlink metadata")
            .file_type()
            .is_symlink(),
        "listed symlink part-0000.chk must remain a symlink"
    );
    assert_eq!(read_bytes_via_file(&real_target), chunk0_bytes);

    write_stderr_marker(&format!("{TEST_NAME}: completed"));
}

#[cfg(windows)]
#[test]
fn test_wrapper_forced_merge_rejects_wildcard_star_and_question_and_allows_verbatim_parent() {
    const TEST_NAME: &str =
        "test_wrapper_forced_merge_rejects_wildcard_star_and_question_and_allows_verbatim_parent";
    let temp = common::make_temp_dir();
    let data = common::seeded_bytes(709, 1024 * 1024 + 64);
    let bundle = create_bundle_on_disk(temp.path(), "wildcard_test.bin", &data, 1024 * 1024);
    let snap = snapshot_bundle_members(&bundle, 2);

    for bad_name in ["part-*.chk", "part-000?.chk"] {
        let dest = bundle.join(bad_name);
        let mut events = 0usize;
        let err = merge_bundle(&bundle, Some(&dest), true, None, |_| events += 1)
            .expect_err("wildcard filename must be rejected");
        assert_eq!(events, 0);
        let expected_msg = format!(
            "Merge output filename contains a wildcard: {}",
            dest.display()
        );
        match err {
            ChunkerError::InvalidArgument(ref msg) => assert_eq!(msg, &expected_msg),
            other => panic!("expected InvalidArgument, got {other:?}"),
        }
        assert_eq!(err.to_string(), format!("Invalid argument: {expected_msg}"));
        for (path, expected_bytes) in &snap {
            assert_eq!(read_bytes_via_file(path), *expected_bytes);
        }
    }

    let ok_dest = std::fs::canonicalize(&bundle)
        .expect("canonicalize bundle")
        .join("merged_verbatim_ok.bin");
    let res = merge_bundle(&bundle, Some(&ok_dest), true, None, |_| {});
    assert_forced_merge_allowed(&bundle, res, &ok_dest, &data, &snap);

    write_stderr_marker(&format!("{TEST_NAME}: completed"));
}

#[test]
fn test_wrapper_forced_merge_member_refusal_precedes_occupied_tmp_file() {
    const TEST_NAME: &str = "test_wrapper_forced_merge_member_refusal_precedes_occupied_tmp_file";
    let temp = common::make_temp_dir();
    let data = common::seeded_bytes(710, 1024 * 1024 + 64);
    let bundle = create_bundle_on_disk(temp.path(), "tmp_order.bin", &data, 1024 * 1024);
    let snap = snapshot_bundle_members(&bundle, 2);

    let dest = bundle.join("part-0000.chk");
    let tmp_sentinel = bundle.join("part-0000.chk.tmp");
    let sentinel_bytes = b"occupied-tmp-sentinel".to_vec();
    std::fs::write(&tmp_sentinel, &sentinel_bytes).expect("write occupied .tmp sentinel");

    let mut events = 0usize;
    let res = merge_bundle(&bundle, Some(&dest), true, None, |_| events += 1);
    assert_bundle_member_refusal(res, &dest);
    assert_eq!(events, 0);
    for (path, expected_bytes) in &snap {
        assert_eq!(read_bytes_via_file(path), *expected_bytes);
    }
    assert_eq!(read_bytes_via_file(&tmp_sentinel), sentinel_bytes);

    write_stderr_marker(&format!("{TEST_NAME}: completed"));
}

#[cfg(not(windows))]
#[test]
fn test_wrapper_forced_merge_allows_unlisted_literal_wildcard_names_on_non_windows() {
    const TEST_NAME: &str =
        "test_wrapper_forced_merge_allows_unlisted_literal_wildcard_names_on_non_windows";
    let temp = common::make_temp_dir();
    let data = common::seeded_bytes(711, 1024 * 1024 + 64);
    let bundle = create_bundle_on_disk(temp.path(), "nonwin_wildcard.bin", &data, 1024 * 1024);
    let snap = snapshot_bundle_members(&bundle, 2);

    for name in ["out-*.bin", "out-?.bin"] {
        let dest = bundle.join(name);
        let res = merge_bundle(&bundle, Some(&dest), true, None, |_| {});
        assert_forced_merge_allowed(&bundle, res, &dest, &data, &snap);
    }

    write_stderr_marker(&format!("{TEST_NAME}: completed"));
}

#[cfg(windows)]
fn assert_contextual_lookup_io_error(
    err: ChunkerError,
    expected_dest: &Path,
    expected_cause: &std::io::Error,
) {
    use std::error::Error as _;

    let expected_display = format!(
        "I/O error: Merge output destination could not be checked: {}: {}",
        expected_dest.display(),
        expected_cause
    );
    let actual_display = err.to_string();
    assert_eq!(actual_display, expected_display);

    match err {
        ChunkerError::Io(ref outer) => {
            assert_eq!(
                outer.kind(),
                expected_cause.kind(),
                "outer ErrorKind mismatch: {outer:?}"
            );
            let cause = outer
                .source()
                .expect("contextual Io error must preserve original io::Error as source")
                .downcast_ref::<std::io::Error>()
                .expect("underlying source must downcast to std::io::Error");
            assert_eq!(
                cause.kind(),
                expected_cause.kind(),
                "cause ErrorKind mismatch"
            );
            assert_eq!(
                cause.raw_os_error(),
                expected_cause.raw_os_error(),
                "cause raw_os_error mismatch"
            );
            assert_eq!(cause.to_string(), expected_cause.to_string());
        }
        other => panic!("expected ChunkerError::Io, got {other:?}"),
    }
}

#[cfg(windows)]
#[test]
fn test_wrapper_forced_merge_propagates_non_not_found_lookup_error() {
    const TEST_NAME: &str = "test_wrapper_forced_merge_propagates_non_not_found_lookup_error";
    let temp = common::make_temp_dir();
    let data = common::seeded_bytes(712, 1024 * 1024 + 64);
    let bundle = create_bundle_on_disk(temp.path(), "lookup_err.bin", &data, 1024 * 1024);
    let snap = snapshot_bundle_members(&bundle, 2);

    let dest = bundle.join("non_member_lookup_err.bin");
    let raw_os_code = 5;
    let fixture_err = std::io::Error::from_raw_os_error(raw_os_code);
    assert_eq!(fixture_err.kind(), ErrorKind::PermissionDenied);

    let mut lookup_calls = 0usize;
    let mut events = 0usize;
    let err = chunker_core::merge::merge_with_member_lookup_unstable(
        &bundle,
        Some(&dest),
        true,
        None,
        |path| {
            lookup_calls += 1;
            assert!(
                lookup_calls <= 1,
                "unexpected extra lookup for {}",
                path.display()
            );
            assert_eq!(path, dest);
            Err(std::io::Error::from_raw_os_error(raw_os_code))
        },
        |_| events += 1,
    )
    .expect_err("non-NotFound lookup error must propagate");

    assert_eq!(lookup_calls, 1);
    assert_eq!(events, 0);
    let expected_cause = std::io::Error::from_raw_os_error(raw_os_code);
    assert_contextual_lookup_io_error(err, &dest, &expected_cause);
    assert_eq!(
        std::fs::symlink_metadata(make_tmp_path(&dest))
            .unwrap_err()
            .kind(),
        ErrorKind::NotFound
    );
    for (path, expected_bytes) in &snap {
        assert_eq!(read_bytes_via_file(path), *expected_bytes);
    }

    write_stderr_marker(&format!("{TEST_NAME}: completed"));
}

fn bundle_supports_case_insensitive_lookup(bundle: &Path, test_name: &str) -> bool {
    let probe_lower = bundle.join("case_probe_nonmember.txt");
    std::fs::write(&probe_lower, b"probe").expect("write disposable case probe file");
    let probe_upper = bundle.join("CASE_PROBE_NONMEMBER.TXT");
    let result = std::fs::symlink_metadata(&probe_upper);
    std::fs::remove_file(&probe_lower).expect("remove disposable case probe file");

    match result {
        Ok(_) => true,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            write_stderr_marker(&format!(
                "{test_name}: skipped (case-insensitive mixed-case fixture unavailable on case-sensitive directory)"
            ));
            false
        }
        Err(err) => panic!("{test_name}: unexpected case-sensitivity probe error: {err}"),
    }
}

#[cfg(windows)]
#[test]
fn test_wrapper_forced_merge_refuses_mixed_case_stored_chunk() {
    const TEST_NAME: &str = "test_wrapper_forced_merge_refuses_mixed_case_stored_chunk";
    let temp = common::make_temp_dir();
    let data = common::seeded_bytes(713, 1024 * 1024 + 64);
    let bundle = create_bundle_on_disk(temp.path(), "mixed_case_chunk.bin", &data, 1024 * 1024);
    if !bundle_supports_case_insensitive_lookup(&bundle, TEST_NAME) {
        return;
    }

    let lower_chunk0 = bundle.join("part-0000.chk");
    let mixed_chunk0 = bundle.join("Part-0000.chk");
    let temp_rename = bundle.join("part-0000.chk.case_tmp");
    std::fs::rename(&lower_chunk0, &temp_rename).expect("rename chunk0 to temp name");
    std::fs::rename(&temp_rename, &mixed_chunk0).expect("rename chunk0 to Part-0000.chk");

    assert!(directory_has_exact_entry_name(&bundle, "Part-0000.chk"));
    assert!(!directory_has_exact_entry_name(&bundle, "part-0000.chk"));
    verify_bundle(&bundle, None, |_| {}).expect("bundle with Part-0000.chk must verify");

    let chunk0_bytes = read_bytes_via_file(&mixed_chunk0);
    let chunk1_bytes = read_bytes_via_file(&bundle.join("part-0001.chk"));
    let manifest_bytes = read_bytes_via_file(&bundle.join("manifest.json"));

    let mut events = 0usize;
    let res = merge_bundle(&bundle, Some(&mixed_chunk0), true, None, |_| events += 1);
    assert_bundle_member_refusal(res, &mixed_chunk0);
    assert_eq!(events, 0);
    assert_eq!(
        std::fs::symlink_metadata(make_tmp_path(&mixed_chunk0))
            .unwrap_err()
            .kind(),
        ErrorKind::NotFound
    );
    assert_eq!(read_bytes_via_file(&mixed_chunk0), chunk0_bytes);
    assert_eq!(
        read_bytes_via_file(&bundle.join("part-0001.chk")),
        chunk1_bytes
    );
    assert_eq!(
        read_bytes_via_file(&bundle.join("manifest.json")),
        manifest_bytes
    );
    verify_bundle(&bundle, None, |_| {}).expect("bundle must still verify");

    write_stderr_marker(&format!("{TEST_NAME}: completed"));
}

#[cfg(windows)]
#[test]
fn test_wrapper_forced_merge_refuses_mixed_case_stored_manifest() {
    const TEST_NAME: &str = "test_wrapper_forced_merge_refuses_mixed_case_stored_manifest";
    let temp = common::make_temp_dir();
    let data = common::seeded_bytes(714, 1024 * 1024 + 64);
    let bundle = create_bundle_on_disk(temp.path(), "mixed_case_manifest.bin", &data, 1024 * 1024);
    if !bundle_supports_case_insensitive_lookup(&bundle, TEST_NAME) {
        return;
    }

    let lower_manifest = bundle.join("manifest.json");
    let mixed_manifest = bundle.join("Manifest.json");
    let temp_rename = bundle.join("manifest.json.case_tmp");
    std::fs::rename(&lower_manifest, &temp_rename).expect("rename manifest to temp name");
    std::fs::rename(&temp_rename, &mixed_manifest).expect("rename manifest to Manifest.json");

    assert!(directory_has_exact_entry_name(&bundle, "Manifest.json"));
    assert!(!directory_has_exact_entry_name(&bundle, "manifest.json"));
    verify_bundle(&bundle, None, |_| {}).expect("bundle with Manifest.json must verify");

    let manifest_bytes = read_bytes_via_file(&mixed_manifest);
    let chunk0_bytes = read_bytes_via_file(&bundle.join("part-0000.chk"));
    let chunk1_bytes = read_bytes_via_file(&bundle.join("part-0001.chk"));

    let mut events = 0usize;
    let res = merge_bundle(&bundle, Some(&mixed_manifest), true, None, |_| events += 1);
    assert_bundle_member_refusal(res, &mixed_manifest);
    assert_eq!(events, 0);
    assert_eq!(
        std::fs::symlink_metadata(make_tmp_path(&mixed_manifest))
            .unwrap_err()
            .kind(),
        ErrorKind::NotFound
    );
    assert_eq!(read_bytes_via_file(&mixed_manifest), manifest_bytes);
    assert_eq!(
        read_bytes_via_file(&bundle.join("part-0000.chk")),
        chunk0_bytes
    );
    assert_eq!(
        read_bytes_via_file(&bundle.join("part-0001.chk")),
        chunk1_bytes
    );
    verify_bundle(&bundle, None, |_| {}).expect("bundle must still verify");

    write_stderr_marker(&format!("{TEST_NAME}: completed"));
}

#[cfg(windows)]
#[test]
fn test_wrapper_forced_merge_canonical_case_probe_propagates_error() {
    const TEST_NAME: &str = "test_wrapper_forced_merge_canonical_case_probe_propagates_error";
    let temp = common::make_temp_dir();
    let data = common::seeded_bytes(715, 1024 * 1024 + 64);
    let bundle = create_bundle_on_disk(temp.path(), "case_probe_seam.bin", &data, 1024 * 1024);
    let snap = snapshot_bundle_members(&bundle, 2);

    let dest = bundle.join("Part-0000.chk");
    let raw_os_code = 5;
    let fixture_err = std::io::Error::from_raw_os_error(raw_os_code);
    assert_eq!(fixture_err.kind(), ErrorKind::PermissionDenied);

    let mut lookup_calls = 0usize;
    let mut events = 0usize;
    let err = chunker_core::merge::merge_with_member_lookup_unstable(
        &bundle,
        Some(&dest),
        true,
        None,
        |path| {
            lookup_calls += 1;
            assert!(
                lookup_calls <= 2,
                "unexpected third lookup for {}",
                path.display()
            );
            if lookup_calls == 1 {
                assert_eq!(path, dest);
                Ok(std::ffi::OsString::from("Part-0000.chk"))
            } else {
                assert_eq!(path, bundle.join("part-0000.chk"));
                Err(std::io::Error::from_raw_os_error(raw_os_code))
            }
        },
        |_| events += 1,
    )
    .expect_err("second lookup non-NotFound error must propagate");

    assert_eq!(lookup_calls, 2);
    assert_eq!(events, 0);
    let expected_cause = std::io::Error::from_raw_os_error(raw_os_code);
    assert_contextual_lookup_io_error(err, &dest, &expected_cause);
    assert_eq!(
        std::fs::symlink_metadata(make_tmp_path(&dest))
            .unwrap_err()
            .kind(),
        ErrorKind::NotFound
    );
    for (path, expected_bytes) in &snap {
        assert_eq!(read_bytes_via_file(path), *expected_bytes);
    }

    write_stderr_marker(&format!("{TEST_NAME}: completed"));
}

#[cfg(windows)]
fn run_canonical_case_probe_allowed_test(
    test_name: &str,
    seed: u64,
    out_filename: &str,
    second_lookup: fn() -> std::io::Result<std::ffi::OsString>,
) {
    let temp = common::make_temp_dir();
    let chunk_size = 1024 * 1024usize;
    let data = common::seeded_bytes(seed, chunk_size + 64);
    let bundle = create_bundle_on_disk(
        temp.path(),
        "case_probe_allow.bin",
        &data,
        chunk_size as u64,
    );
    let snap = snapshot_bundle_members(&bundle, 2);

    let dest = bundle.join(out_filename);
    let expected_second_path = bundle.join("part-0000.chk");
    let mut lookup_calls = 0usize;
    let mut events = Vec::new();

    let returned = chunker_core::merge::merge_with_member_lookup_unstable(
        &bundle,
        Some(&dest),
        true,
        None,
        |path| {
            lookup_calls += 1;
            assert!(
                lookup_calls <= 2,
                "{test_name}: unexpected third lookup call for {}",
                path.display()
            );
            if lookup_calls == 1 {
                assert_eq!(path, dest);
                Ok(std::ffi::OsString::from("Part-0000.chk"))
            } else {
                assert_eq!(path, expected_second_path);
                second_lookup()
            }
        },
        |ev| events.push(ev),
    )
    .unwrap_or_else(|e| panic!("{test_name}: merge should succeed, got {e}"));

    assert_eq!(lookup_calls, 2);
    assert_eq!(returned, dest);
    assert_eq!(read_bytes_via_file(&dest), data);

    assert_eq!(events.len(), 2);
    assert_eq!(events[0].operation, chunker_core::OperationKind::Merge);
    assert_eq!(events[0].current_chunk, 0);
    assert_eq!(events[0].total_chunks, 2);
    assert_eq!(events[0].bytes_processed, chunk_size as u64);
    assert_eq!(events[0].total_bytes, data.len() as u64);
    assert_eq!(events[1].operation, chunker_core::OperationKind::Merge);
    assert_eq!(events[1].current_chunk, 1);
    assert_eq!(events[1].total_chunks, 2);
    assert_eq!(events[1].bytes_processed, data.len() as u64);
    assert_eq!(events[1].total_bytes, data.len() as u64);

    assert_eq!(
        std::fs::symlink_metadata(make_tmp_path(&dest))
            .unwrap_err()
            .kind(),
        ErrorKind::NotFound
    );
    for (path, expected_bytes) in &snap {
        assert_eq!(read_bytes_via_file(path), *expected_bytes);
    }
    verify_bundle(&bundle, None, |_| {}).expect("bundle must still verify");

    write_stderr_marker(&format!("{test_name}: completed"));
}

#[cfg(windows)]
#[test]
fn test_wrapper_forced_merge_canonical_case_probe_allows_different_stored_name() {
    run_canonical_case_probe_allowed_test(
        "test_wrapper_forced_merge_canonical_case_probe_allows_different_stored_name",
        716,
        "harmless_nonmember_diff_name.bin",
        || Ok(std::ffi::OsString::from("part-0000.chk")),
    );
}

#[cfg(windows)]
#[test]
fn test_wrapper_forced_merge_canonical_case_probe_allows_not_found() {
    run_canonical_case_probe_allowed_test(
        "test_wrapper_forced_merge_canonical_case_probe_allows_not_found",
        717,
        "harmless_nonmember_not_found.bin",
        || Err(std::io::Error::from_raw_os_error(2)),
    );
}

#[cfg(windows)]
fn run_initial_lookup_allowed_test(
    test_name: &str,
    seed: u64,
    out_filename: &str,
    first_lookup: fn() -> std::io::Result<std::ffi::OsString>,
) {
    let temp = common::make_temp_dir();
    let chunk_size = 1024 * 1024usize;
    let data = common::seeded_bytes(seed, chunk_size + 64);
    let bundle = create_bundle_on_disk(temp.path(), "init_allow.bin", &data, chunk_size as u64);
    let snap = snapshot_bundle_members(&bundle, 2);

    let dest = bundle.join(out_filename);
    let mut lookup_calls = 0usize;
    let mut events = Vec::new();

    let returned = chunker_core::merge::merge_with_member_lookup_unstable(
        &bundle,
        Some(&dest),
        true,
        None,
        |path| {
            lookup_calls += 1;
            assert!(
                lookup_calls <= 1,
                "{test_name}: unexpected extra lookup call for {}",
                path.display()
            );
            assert_eq!(path, dest);
            first_lookup()
        },
        |ev| events.push(ev),
    )
    .unwrap_or_else(|e| panic!("{test_name}: merge should succeed, got {e}"));

    assert_eq!(lookup_calls, 1);
    assert_eq!(returned, dest);
    assert_eq!(read_bytes_via_file(&dest), data);
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].bytes_processed, chunk_size as u64);
    assert_eq!(events[1].bytes_processed, data.len() as u64);
    assert_eq!(
        std::fs::symlink_metadata(make_tmp_path(&dest))
            .unwrap_err()
            .kind(),
        ErrorKind::NotFound
    );
    for (path, expected_bytes) in &snap {
        assert_eq!(read_bytes_via_file(path), *expected_bytes);
    }
    verify_bundle(&bundle, None, |_| {}).expect("bundle must still verify");
    write_stderr_marker(&format!("{TEST_NAME}: completed", TEST_NAME = test_name));
}

#[cfg(windows)]
fn run_lookup_refusal_test(
    test_name: &str,
    seed: u64,
    out_filename: &str,
    is_second_lookup: bool,
    injected_err: fn() -> std::io::Error,
) {
    let temp = common::make_temp_dir();
    let data = common::seeded_bytes(seed, 1024 * 1024 + 64);
    let bundle = create_bundle_on_disk(temp.path(), "lookup_refuse.bin", &data, 1024 * 1024);
    let snap = snapshot_bundle_members(&bundle, 2);

    let dest = bundle.join(out_filename);
    let expected_second = bundle.join("part-0000.chk");
    let max_calls = if is_second_lookup { 2 } else { 1 };
    let mut lookup_calls = 0usize;
    let mut events = 0usize;

    let err = chunker_core::merge::merge_with_member_lookup_unstable(
        &bundle,
        Some(&dest),
        true,
        None,
        |path| {
            lookup_calls += 1;
            assert!(
                lookup_calls <= max_calls,
                "{test_name}: unexpected lookup call #{lookup_calls} for {}",
                path.display()
            );
            if lookup_calls == 1 {
                assert_eq!(path, dest);
                if is_second_lookup {
                    Ok(std::ffi::OsString::from("Part-0000.chk"))
                } else {
                    Err(injected_err())
                }
            } else {
                assert_eq!(path, expected_second);
                Err(injected_err())
            }
        },
        |_| events += 1,
    )
    .expect_err("lookup error must fail closed");

    assert_eq!(lookup_calls, max_calls);
    assert_eq!(events, 0);
    let expected_cause = injected_err();
    assert_contextual_lookup_io_error(err, &dest, &expected_cause);
    assert_eq!(
        std::fs::symlink_metadata(make_tmp_path(&dest))
            .unwrap_err()
            .kind(),
        ErrorKind::NotFound
    );
    for (path, expected_bytes) in &snap {
        assert_eq!(read_bytes_via_file(path), *expected_bytes);
    }
    verify_bundle(&bundle, None, |_| {}).expect("bundle must still verify");
    write_stderr_marker(&format!("{test_name}: completed"));
}

#[cfg(windows)]
#[test]
fn test_wrapper_forced_merge_initial_lookup_raw_error_2_allows_absence() {
    run_initial_lookup_allowed_test(
        "test_wrapper_forced_merge_initial_lookup_raw_error_2_allows_absence",
        718,
        "harmless_init_raw2.bin",
        || Err(std::io::Error::from_raw_os_error(2)),
    );
}

#[cfg(windows)]
#[test]
fn test_wrapper_forced_merge_initial_lookup_raw_error_3_fails_closed() {
    run_lookup_refusal_test(
        "test_wrapper_forced_merge_initial_lookup_raw_error_3_fails_closed",
        719,
        "harmless_init_raw3.bin",
        false,
        || std::io::Error::from_raw_os_error(3),
    );
}

#[cfg(windows)]
#[test]
fn test_wrapper_forced_merge_initial_lookup_not_found_without_raw_code_fails_closed() {
    run_lookup_refusal_test(
        "test_wrapper_forced_merge_initial_lookup_not_found_without_raw_code_fails_closed",
        720,
        "harmless_init_no_raw.bin",
        false,
        || {
            std::io::Error::new(
                ErrorKind::NotFound,
                "synthetic initial NotFound without raw code",
            )
        },
    );
}

#[cfg(windows)]
#[test]
fn test_wrapper_forced_merge_second_lookup_raw_error_3_fails_closed() {
    run_lookup_refusal_test(
        "test_wrapper_forced_merge_second_lookup_raw_error_3_fails_closed",
        721,
        "harmless_second_raw3.bin",
        true,
        || std::io::Error::from_raw_os_error(3),
    );
}

#[cfg(windows)]
#[test]
fn test_wrapper_forced_merge_second_lookup_not_found_without_raw_code_fails_closed() {
    run_lookup_refusal_test(
        "test_wrapper_forced_merge_second_lookup_not_found_without_raw_code_fails_closed",
        722,
        "harmless_second_no_raw.bin",
        true,
        || {
            std::io::Error::new(
                ErrorKind::NotFound,
                "synthetic second NotFound without raw code",
            )
        },
    );
}

#[cfg(windows)]
fn utf16_len(s: &std::ffi::OsStr) -> usize {
    use std::os::windows::ffi::OsStrExt;
    s.encode_wide().count()
}

#[cfg(windows)]
fn to_verbatim_lp(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    if s.starts_with(r"\\?\") {
        p.to_path_buf()
    } else {
        PathBuf::from(format!(r"\\?\{s}"))
    }
}

#[cfg(windows)]
fn create_preserved_long_bundle(
    tag: &str,
    seed: u64,
    min_bundle_len: usize,
) -> (PathBuf, PathBuf, PathBuf, Vec<u8>) {
    let preserved_root = tempfile::Builder::new()
        .prefix(&format!("chunker_lp_{tag}_"))
        .tempdir()
        .expect("create preserved scratch directory")
        .keep();

    let mut parent = preserved_root.clone();
    let seg = "seg_0123456789abcdef";
    while utf16_len(parent.as_os_str()) + 1 + 25 < min_bundle_len {
        parent = parent.join(seg);
    }
    let cur = utf16_len(parent.as_os_str());
    let pad_len = min_bundle_len.saturating_sub(cur + 1 + 2);
    let bundle = parent.join(format!("b_{}", "x".repeat(pad_len.max(1))));

    let vparent = to_verbatim_lp(&parent);
    std::fs::create_dir_all(&vparent).expect("create long parent dirs");
    let src_path = vparent.join("src.bin");
    let data = common::seeded_bytes(seed, 1024 * 1024 + 64);
    std::fs::write(&src_path, &data).expect("write long fixture src.bin");
    let vbundle = to_verbatim_lp(&bundle);
    chunker_core::split_file(&src_path, &vparent, 1024 * 1024, None, |_| {})
        .expect("split_file long fixture");
    std::fs::rename(vparent.join("src.bin.chunks"), &vbundle).expect("rename bundle to long dir");

    verify_bundle(&vbundle, None, |_| {}).expect("long fixture bundle must verify");
    write_stderr_marker(&format!(
        "PRESERVED_FIXTURE[{tag}]: root={} bundle={} (len={})",
        preserved_root.display(),
        bundle.display(),
        utf16_len(bundle.as_os_str())
    ));
    (preserved_root, parent, bundle, data)
}

#[cfg(windows)]
fn log_lp_path_metrics(tag: &str, cwd: &Path, supplied: &Path) {
    let joined = if supplied.is_absolute() {
        supplied.to_path_buf()
    } else {
        cwd.join(supplied)
    };
    let normalized = std::path::absolute(&joined).unwrap_or_else(|_| joined.clone());
    write_stderr_marker(&format!(
        "LP_METRICS[{tag}]: cwd={} (len={}) supplied={:?} (len={}) literal_joined={} (len={}) normalized_abs={} (len={})",
        cwd.display(),
        utf16_len(cwd.as_os_str()),
        supplied.display(),
        utf16_len(supplied.as_os_str()),
        joined.display(),
        utf16_len(joined.as_os_str()),
        normalized.display(),
        utf16_len(normalized.as_os_str()),
    ));
}

#[cfg(windows)]
fn snapshot_verbatim_bundle(bundle: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let vbundle = to_verbatim_lp(bundle);
    ["manifest.json", "part-0000.chk", "part-0001.chk"]
        .into_iter()
        .map(|name| {
            let vp = vbundle.join(name);
            let bytes = read_bytes_via_file(&vp);
            (vp, bytes)
        })
        .collect()
}

#[cfg(windows)]
#[test]
fn test_wrapper_forced_merge_short_absent_inside_bundle_succeeds() {
    const TEST_NAME: &str = "test_wrapper_forced_merge_short_absent_inside_bundle_succeeds";
    let preserved_root = tempfile::Builder::new()
        .prefix("chunker_lp_short_absent_")
        .tempdir()
        .expect("create preserved short scratch dir")
        .keep();
    let chunk_size = 1024 * 1024usize;
    let data = common::seeded_bytes(723, chunk_size + 64);
    let bundle = create_bundle_on_disk(
        &preserved_root,
        "short_absent.bin",
        &data,
        chunk_size as u64,
    );
    let snap = snapshot_verbatim_bundle(&bundle);

    let dest = bundle.join("short_absent_out.bin");
    let cwd = std::env::current_dir().expect("get cwd");
    log_lp_path_metrics(TEST_NAME, &cwd, &dest);

    let mut events = Vec::new();
    let returned = merge_bundle(&bundle, Some(&dest), true, None, |ev| events.push(ev))
        .expect("short absent inside bundle must succeed");
    assert_eq!(returned, dest);
    assert_eq!(read_bytes_via_file(&dest), data);
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].bytes_processed, chunk_size as u64);
    assert_eq!(events[1].bytes_processed, data.len() as u64);
    assert_eq!(
        std::fs::symlink_metadata(make_tmp_path(&dest))
            .unwrap_err()
            .kind(),
        ErrorKind::NotFound
    );
    for (vp, expected) in &snap {
        assert_eq!(read_bytes_via_file(vp), *expected);
    }
    verify_bundle(&bundle, None, |_| {}).expect("bundle must still verify");
    write_stderr_marker(&format!("{TEST_NAME}: completed"));
}

#[cfg(windows)]
#[test]
fn test_wrapper_forced_merge_long_ordinary_abs_listed_chunk_fails_closed() {
    const TEST_NAME: &str = "test_wrapper_forced_merge_long_ordinary_abs_listed_chunk_fails_closed";
    let cwd = std::env::current_dir().expect("get cwd");

    for (idx, sp_kind) in ["case", "dot", "space", "short83"].into_iter().enumerate() {
        let (_root, _parent, bundle, _data) =
            create_preserved_long_bundle(&format!("abs_{sp_kind}"), 724 + idx as u64, 270);
        let snap = snapshot_verbatim_bundle(&bundle);
        let spelling = match sp_kind {
            "case" => "PART-0000.CHK".to_string(),
            "dot" => "part-0000.chk.".to_string(),
            "space" => "part-0000.chk ".to_string(),
            "short83" => match dir_x_short_name(&to_verbatim_lp(&bundle), "part-0000.chk") {
                Some(sn) => sn,
                None => {
                    write_stderr_marker(&format!(
                        "{TEST_NAME}[{sp_kind}]: skipped (8.3 short name unavailable on long fixture)"
                    ));
                    continue;
                }
            },
            _ => unreachable!(),
        };

        let dest = bundle.join(&spelling);
        log_lp_path_metrics(&format!("{TEST_NAME}[{sp_kind}]"), &cwd, &dest);

        let mut events = 0usize;
        let res = merge_bundle(&bundle, Some(&dest), true, None, |_| events += 1);
        let err = res.expect_err(&format!(
            "{TEST_NAME}[{sp_kind}]: long ordinary abs destination must fail closed"
        ));
        assert_eq!(events, 0);
        assert_contextual_lookup_io_error(err, &dest, &std::io::Error::from_raw_os_error(3));
        assert_eq!(
            std::fs::symlink_metadata(to_verbatim_lp(&make_tmp_path(&dest)))
                .unwrap_err()
                .kind(),
            ErrorKind::NotFound
        );
        for (vp, expected) in &snap {
            assert_eq!(read_bytes_via_file(vp), *expected);
        }
        verify_bundle(&to_verbatim_lp(&bundle), None, |_| {}).expect("bundle must still verify");
    }

    write_stderr_marker(&format!("{TEST_NAME}: completed"));
}

#[cfg(windows)]
#[test]
fn test_wrapper_forced_merge_long_ordinary_rel_and_short_rel_listed_chunk_fails_closed() {
    const TEST_NAME: &str =
        "test_wrapper_forced_merge_long_ordinary_rel_and_short_rel_listed_chunk_fails_closed";

    if let Ok(mode) = std::env::var("CHUNKER_LP_REL_MODE") {
        let child_cwd = PathBuf::from(std::env::var("CHUNKER_LP_CHILD_CWD").unwrap());
        std::env::set_current_dir(&child_cwd).expect("child set_current_dir");
        let bundle = PathBuf::from(std::env::var("CHUNKER_LP_BUNDLE").unwrap());
        let bundle_arg = PathBuf::from(std::env::var("CHUNKER_LP_BUNDLE_ARG").unwrap());
        let dest = PathBuf::from(std::env::var("CHUNKER_LP_DEST").unwrap());
        let cwd = std::env::current_dir().expect("child get cwd");
        let snap = snapshot_verbatim_bundle(&bundle);
        log_lp_path_metrics(&mode, &cwd, &dest);

        // Resolve dest's parent from the child's actual cwd and preserve the exact .tmp leaf spelling
        // with no unresolved `.\` components in the verbatim inspection path.
        let tmp_rel = make_tmp_path(&dest);
        let tmp_leaf = tmp_rel.file_name().expect("tmp filename");
        let resolved_parent = std::fs::canonicalize(cwd.join(chunker_core::safe_parent(&dest)))
            .expect("canonicalize dest parent from child cwd");
        let inspect_tmp_verbatim = resolved_parent.join(tmp_leaf);
        assert!(
            inspect_tmp_verbatim.to_string_lossy().starts_with(r"\\?\"),
            "inspection path must be verbatim: {}",
            inspect_tmp_verbatim.display()
        );
        assert!(
            !inspect_tmp_verbatim.components().any(|c| matches!(
                c,
                std::path::Component::CurDir | std::path::Component::ParentDir
            )),
            "inspection path must contain no . or .. components: {}",
            inspect_tmp_verbatim.display()
        );

        // Prove the inspection path reads the actual .tmp location created via ordinary relative path.
        let marker_bytes = format!("tmp-marker-{mode}-pid-{}", std::process::id()).into_bytes();
        std::fs::write(&tmp_rel, &marker_bytes).expect("write ordinary relative .tmp marker");
        let readback = read_bytes_via_file(&inspect_tmp_verbatim);
        assert_eq!(readback, marker_bytes);
        write_stderr_marker(&format!(
            "TMP_MARKER_READBACK[{mode}]: inspect={} len={} matched=true",
            inspect_tmp_verbatim.display(),
            readback.len()
        ));
        std::fs::remove_file(&tmp_rel).expect("remove ordinary relative .tmp marker");
        assert_eq!(
            std::fs::symlink_metadata(&inspect_tmp_verbatim)
                .unwrap_err()
                .kind(),
            ErrorKind::NotFound
        );

        let mut events = 0usize;
        let err = merge_bundle(&bundle_arg, Some(&dest), true, None, |_| events += 1).expect_err(
            &format!("{mode}: long relative destination must fail closed"),
        );
        assert_eq!(events, 0);
        assert_contextual_lookup_io_error(err, &dest, &std::io::Error::from_raw_os_error(3));
        assert_eq!(
            std::fs::symlink_metadata(&inspect_tmp_verbatim)
                .unwrap_err()
                .kind(),
            ErrorKind::NotFound
        );
        for (vp, expected) in &snap {
            assert_eq!(read_bytes_via_file(vp), *expected);
        }
        verify_bundle(&to_verbatim_lp(&bundle), None, |_| {}).expect("bundle must still verify");
        write_stderr_marker(&format!("{TEST_NAME}[{mode}]: child completed"));
        return;
    }

    let exe = std::env::current_exe().expect("current_exe for long rel child");
    for (idx, (form, sp_kind)) in [
        ("rel", "case"),
        ("rel", "dot"),
        ("rel", "space"),
        ("rel", "short83"),
        ("short_rel", "case"),
        ("short_rel", "dot"),
        ("short_rel", "space"),
        ("short_rel", "short83"),
    ]
    .into_iter()
    .enumerate()
    {
        let mode = format!("{form}_{sp_kind}");
        let min_len = if form == "short_rel" { 250 } else { 270 };
        let (root, _parent, bundle, _data) =
            create_preserved_long_bundle(&mode, 730 + idx as u64, min_len);
        let spelling = match sp_kind {
            "case" => "PART-0000.CHK".to_string(),
            "dot" => "part-0000.chk.".to_string(),
            "space" => "part-0000.chk ".to_string(),
            "short83" => match dir_x_short_name(&to_verbatim_lp(&bundle), "part-0000.chk") {
                Some(sn) => sn,
                None => {
                    write_stderr_marker(&format!(
                        "{TEST_NAME}[{mode}]: skipped (8.3 short name unavailable)"
                    ));
                    continue;
                }
            },
            _ => unreachable!(),
        };

        let (child_cwd, bundle_arg, dest_arg) = if form == "rel" {
            let rel_b = bundle.strip_prefix(&root).unwrap().to_path_buf();
            let rel_d = rel_b.join(&spelling);
            (root.clone(), rel_b, rel_d)
        } else {
            (
                bundle.clone(),
                PathBuf::from("."),
                PathBuf::from(".").join(&spelling),
            )
        };

        let out = std::process::Command::new(&exe)
            .current_dir(&root)
            .env("CHUNKER_LP_REL_MODE", &mode)
            .env("CHUNKER_LP_CHILD_CWD", &child_cwd)
            .env("CHUNKER_LP_BUNDLE", &bundle)
            .env("CHUNKER_LP_BUNDLE_ARG", &bundle_arg)
            .env("CHUNKER_LP_DEST", &dest_arg)
            .args(["--exact", TEST_NAME, "--nocapture"])
            .output()
            .expect("spawn long rel child");
        let stderr = String::from_utf8_lossy(&out.stderr);
        eprint!("{stderr}");
        assert!(
            out.status.success(),
            "child {mode} failed (code={:?}):\nstdout:\n{}\nstderr:\n{}",
            out.status.code(),
            String::from_utf8_lossy(&out.stdout),
            stderr
        );
        let marker = format!("{TEST_NAME}[{mode}]: child completed");
        assert!(stderr.contains(&marker), "missing marker {marker}");
    }

    write_stderr_marker(&format!("{TEST_NAME}: completed"));
}

#[cfg(windows)]
#[test]
fn test_wrapper_forced_merge_valid_long_output_outside_bundle_succeeds() {
    const TEST_NAME: &str = "test_wrapper_forced_merge_valid_long_output_outside_bundle_succeeds";
    let (root, _parent, bundle, data) = create_preserved_long_bundle("long_outside_ok", 741, 270);
    let snap = snapshot_verbatim_bundle(&bundle);

    let mut outside_dir = root.join("outside_branch");
    let seg = "out_0123456789abcdef";
    while utf16_len(outside_dir.as_os_str()) < 265 {
        outside_dir = outside_dir.join(seg);
    }
    std::fs::create_dir_all(to_verbatim_lp(&outside_dir)).expect("create long outside dir");
    let dest = outside_dir.join("restored_long_outside.bin");
    let cwd = std::env::current_dir().expect("get cwd");
    log_lp_path_metrics(TEST_NAME, &cwd, &dest);

    let mut events = Vec::new();
    let returned = merge_bundle(&bundle, Some(&dest), true, None, |ev| events.push(ev))
        .expect("valid long output outside bundle must succeed");
    assert_eq!(returned, dest);
    assert_eq!(read_bytes_via_file(&to_verbatim_lp(&dest)), data);
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].bytes_processed, (1024 * 1024) as u64);
    assert_eq!(events[1].bytes_processed, data.len() as u64);
    assert_eq!(
        std::fs::symlink_metadata(to_verbatim_lp(&make_tmp_path(&dest)))
            .unwrap_err()
            .kind(),
        ErrorKind::NotFound
    );
    for (vp, expected) in &snap {
        assert_eq!(read_bytes_via_file(vp), *expected);
    }
    verify_bundle(&to_verbatim_lp(&bundle), None, |_| {}).expect("bundle must still verify");
    write_stderr_marker(&format!("{TEST_NAME}: completed"));
}

#[cfg(windows)]
#[test]
fn test_wrapper_forced_merge_verbatim_long_inside_bundle_behavior() {
    const TEST_NAME: &str = "test_wrapper_forced_merge_verbatim_long_inside_bundle_behavior";
    let (_root, _parent, bundle, data) = create_preserved_long_bundle("verbatim_long_in", 742, 270);
    let snap = snapshot_verbatim_bundle(&bundle);
    let cwd = std::env::current_dir().expect("get cwd");
    let vbundle = to_verbatim_lp(&bundle);

    // 1. Verbatim case variant & short name must still be refused as bundle members
    let short_opt = dir_x_short_name(&vbundle, "part-0000.chk");
    let mut member_spellings = vec!["PART-0000.CHK".to_string()];
    if let Some(ref sn) = short_opt {
        member_spellings.push(sn.clone());
    } else {
        write_stderr_marker(&format!(
            "{TEST_NAME}: 8.3 short name unavailable on verbatim long fixture"
        ));
    }

    for sp in &member_spellings {
        let vdest = vbundle.join(sp);
        log_lp_path_metrics(&format!("{TEST_NAME}[refuse_{sp}]"), &cwd, &vdest);
        let mut events = 0usize;
        let res = merge_bundle(&vbundle, Some(&vdest), true, None, |_| events += 1);
        assert_bundle_member_refusal(res, &vdest);
        assert_eq!(events, 0);
        assert_eq!(
            std::fs::symlink_metadata(make_tmp_path(&vdest))
                .unwrap_err()
                .kind(),
            ErrorKind::NotFound
        );
        for (vp, expected) in &snap {
            assert_eq!(read_bytes_via_file(vp), *expected);
        }
    }

    // 2. Verbatim trailing-dot & trailing-space must remain allowed and create distinct entries
    for suffix in ["part-0000.chk.", "part-0000.chk "] {
        let vdest = vbundle.join(suffix);
        log_lp_path_metrics(&format!("{TEST_NAME}[allow_{suffix:?}]"), &cwd, &vdest);
        let mut events = Vec::new();
        let returned = merge_bundle(&vbundle, Some(&vdest), true, None, |ev| events.push(ev))
            .unwrap_or_else(|e| panic!("verbatim {suffix:?} should succeed: {e}"));
        assert_eq!(returned, vdest);
        assert!(directory_has_exact_entry_name(&vbundle, suffix));
        assert_eq!(read_bytes_via_file(&vdest), data);
        assert_eq!(events.len(), 2);
        assert_eq!(
            std::fs::symlink_metadata(make_tmp_path(&vdest))
                .unwrap_err()
                .kind(),
            ErrorKind::NotFound
        );
        for (vp, expected) in &snap {
            assert_eq!(read_bytes_via_file(vp), *expected);
        }
    }

    verify_bundle(&vbundle, None, |_| {}).expect("bundle must still verify");
    write_stderr_marker(&format!("{TEST_NAME}: completed"));
}

#[cfg(not(windows))]
fn rename_bundle_member_case(bundle: &Path, from_name: &str, to_name: &str) {
    let from = bundle.join(from_name);
    let to = bundle.join(to_name);
    let tmp = bundle.join(format!("{from_name}.case_tmp"));
    std::fs::rename(&from, &tmp).expect("rename member to temp case name");
    std::fs::rename(&tmp, &to).expect("rename member to mixed-case name");
    assert!(directory_has_exact_entry_name(bundle, to_name));
    assert!(!directory_has_exact_entry_name(bundle, from_name));
}

#[cfg(not(windows))]
#[test]
fn test_wrapper_forced_merge_refuses_mixed_case_stored_regular_members_on_case_insensitive_non_windows()
 {
    const TEST_NAME: &str = "test_wrapper_forced_merge_refuses_mixed_case_stored_regular_members_on_case_insensitive_non_windows";
    // Regular chunk stored as Part-0000.chk
    {
        let temp = common::make_temp_dir();
        let data = common::seeded_bytes(751, 1024 * 1024 + 64);
        let bundle = create_bundle_on_disk(temp.path(), "ci_reg_chunk.bin", &data, 1024 * 1024);
        if !bundle_supports_case_insensitive_lookup(&bundle, TEST_NAME) {
            return;
        }
        rename_bundle_member_case(&bundle, "part-0000.chk", "Part-0000.chk");
        verify_bundle(&bundle, None, |_| {}).expect("bundle with Part-0000.chk must verify");

        let stored_path = bundle.join("Part-0000.chk");
        let stored_bytes = read_bytes_via_file(&stored_path);
        for spelling in ["Part-0000.chk", "PART-0000.CHK"] {
            let dest = bundle.join(spelling);
            let mut events = 0usize;
            let res = merge_bundle(&bundle, Some(&dest), true, None, |_| events += 1);
            assert_bundle_member_refusal(res, &dest);
            assert_eq!(events, 0);
            assert_eq!(
                std::fs::symlink_metadata(make_tmp_path(&dest))
                    .unwrap_err()
                    .kind(),
                ErrorKind::NotFound
            );
            assert_eq!(read_bytes_via_file(&stored_path), stored_bytes);
            verify_bundle(&bundle, None, |_| {}).expect("bundle must still verify");
        }
    }

    // Regular manifest stored as Manifest.json
    {
        let temp = common::make_temp_dir();
        let data = common::seeded_bytes(752, 1024 * 1024 + 64);
        let bundle = create_bundle_on_disk(temp.path(), "ci_reg_manifest.bin", &data, 1024 * 1024);
        rename_bundle_member_case(&bundle, "manifest.json", "Manifest.json");
        verify_bundle(&bundle, None, |_| {}).expect("bundle with Manifest.json must verify");

        let stored_path = bundle.join("Manifest.json");
        let stored_bytes = read_bytes_via_file(&stored_path);
        for spelling in ["Manifest.json", "MANIFEST.JSON"] {
            let dest = bundle.join(spelling);
            let mut events = 0usize;
            let res = merge_bundle(&bundle, Some(&dest), true, None, |_| events += 1);
            assert_bundle_member_refusal(res, &dest);
            assert_eq!(events, 0);
            assert_eq!(
                std::fs::symlink_metadata(make_tmp_path(&dest))
                    .unwrap_err()
                    .kind(),
                ErrorKind::NotFound
            );
            assert_eq!(read_bytes_via_file(&stored_path), stored_bytes);
            verify_bundle(&bundle, None, |_| {}).expect("bundle must still verify");
        }
    }

    write_stderr_marker(&format!("{TEST_NAME}: completed"));
}

#[cfg(not(windows))]
#[test]
fn test_wrapper_forced_merge_refuses_mixed_case_stored_symlink_members_on_case_insensitive_non_windows()
 {
    const TEST_NAME: &str = "test_wrapper_forced_merge_refuses_mixed_case_stored_symlink_members_on_case_insensitive_non_windows";
    // Symlink chunk stored as Part-0000.chk
    {
        let temp = common::make_temp_dir();
        let data = common::seeded_bytes(753, 1024 * 1024 + 64);
        let bundle = create_bundle_on_disk(temp.path(), "ci_sym_chunk.bin", &data, 1024 * 1024);
        if !bundle_supports_case_insensitive_lookup(&bundle, TEST_NAME) {
            return;
        }
        let chunk0_bytes = read_bytes_via_file(&bundle.join("part-0000.chk"));
        let target = temp.path().join("real_chunk0.bin");
        std::fs::write(&target, &chunk0_bytes).unwrap();
        std::fs::remove_file(bundle.join("part-0000.chk")).unwrap();
        let link_path = bundle.join("Part-0000.chk");
        create_file_symlink(&target, &link_path).unwrap();
        assert!(directory_has_exact_entry_name(&bundle, "Part-0000.chk"));
        verify_bundle(&bundle, None, |_| {}).expect("symlink chunk bundle must verify");

        for spelling in ["Part-0000.chk", "PART-0000.CHK"] {
            let dest = bundle.join(spelling);
            let mut events = 0usize;
            let res = merge_bundle(&bundle, Some(&dest), true, None, |_| events += 1);
            assert_bundle_member_refusal(res, &dest);
            assert_eq!(events, 0);
            assert!(
                std::fs::symlink_metadata(&link_path)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert_eq!(read_bytes_via_file(&target), chunk0_bytes);
            assert_eq!(
                std::fs::symlink_metadata(make_tmp_path(&dest))
                    .unwrap_err()
                    .kind(),
                ErrorKind::NotFound
            );
            verify_bundle(&bundle, None, |_| {}).expect("bundle must still verify");
        }
    }

    // Symlink manifest stored as Manifest.json
    {
        let temp = common::make_temp_dir();
        let data = common::seeded_bytes(754, 1024 * 1024 + 64);
        let bundle = create_bundle_on_disk(temp.path(), "ci_sym_manifest.bin", &data, 1024 * 1024);
        let manifest_bytes = read_bytes_via_file(&bundle.join("manifest.json"));
        let target = temp.path().join("real_manifest.json");
        std::fs::write(&target, &manifest_bytes).unwrap();
        std::fs::remove_file(bundle.join("manifest.json")).unwrap();
        let link_path = bundle.join("Manifest.json");
        create_file_symlink(&target, &link_path).unwrap();
        assert!(directory_has_exact_entry_name(&bundle, "Manifest.json"));
        verify_bundle(&bundle, None, |_| {}).expect("symlink manifest bundle must verify");

        for spelling in ["Manifest.json", "MANIFEST.JSON"] {
            let dest = bundle.join(spelling);
            let mut events = 0usize;
            let res = merge_bundle(&bundle, Some(&dest), true, None, |_| events += 1);
            assert_bundle_member_refusal(res, &dest);
            assert_eq!(events, 0);
            assert!(
                std::fs::symlink_metadata(&link_path)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert_eq!(read_bytes_via_file(&target), manifest_bytes);
            assert_eq!(
                std::fs::symlink_metadata(make_tmp_path(&dest))
                    .unwrap_err()
                    .kind(),
                ErrorKind::NotFound
            );
            verify_bundle(&bundle, None, |_| {}).expect("bundle must still verify");
        }
    }

    write_stderr_marker(&format!("{TEST_NAME}: completed"));
}

#[cfg(not(windows))]
#[test]
fn test_wrapper_forced_merge_allows_distinct_case_and_hard_link_on_case_sensitive_non_windows() {
    const TEST_NAME: &str = "test_wrapper_forced_merge_allows_distinct_case_and_hard_link_on_case_sensitive_non_windows";
    // Distinct-case regular entry alongside protected canonical chunk
    {
        let temp = common::make_temp_dir();
        let data = common::seeded_bytes(755, 1024 * 1024 + 64);
        let bundle = create_bundle_on_disk(temp.path(), "cs_distinct.bin", &data, 1024 * 1024);
        let upper_chunk0 = bundle.join("PART-0000.CHK");
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&upper_chunk0)
        {
            Ok(mut f) => {
                use std::io::Write as _;
                f.write_all(b"distinct uppercase entry").unwrap();
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                write_stderr_marker(&format!(
                    "{TEST_NAME}: skipped (directory is case-insensitive)"
                ));
                return;
            }
            Err(e) => panic!("{TEST_NAME}: unexpected probe error: {e}"),
        }
        let snap = snapshot_bundle_members(&bundle, 2);
        let res = merge_bundle(&bundle, Some(&upper_chunk0), true, None, |_| {});
        assert_forced_merge_allowed(&bundle, res, &upper_chunk0, &data, &snap);
    }

    // Separate hard-link with distinct case name referencing protected canonical chunk
    {
        let temp = common::make_temp_dir();
        let data = common::seeded_bytes(756, 1024 * 1024 + 64);
        let bundle = create_bundle_on_disk(temp.path(), "cs_hardlink.bin", &data, 1024 * 1024);
        let snap = snapshot_bundle_members(&bundle, 2);
        let link_upper = bundle.join("PART-0000.CHK");
        std::fs::hard_link(bundle.join("part-0000.chk"), &link_upper)
            .expect("create distinct-case hard link in case-sensitive directory");
        let res = merge_bundle(&bundle, Some(&link_upper), true, None, |_| {});
        assert_forced_merge_allowed(&bundle, res, &link_upper, &data, &snap);
    }

    write_stderr_marker(&format!("{TEST_NAME}: completed"));
}

// -----------------------------------------------------------------------------
// Default-output resolution regressions, controls, and intermediate-link tests
// -----------------------------------------------------------------------------

#[derive(Debug, PartialEq, Eq)]
struct DirEntrySnapshot {
    name: String,
    is_file: bool,
    is_dir: bool,
    is_symlink: bool,
    contents: Option<Vec<u8>>,
}

fn snapshot_dir_entries(dir: &Path) -> Vec<DirEntrySnapshot> {
    let mut out = Vec::new();
    for entry_res in std::fs::read_dir(dir).expect("read_dir for directory snapshot") {
        let entry = entry_res.expect("dir entry");
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path).expect("symlink_metadata for snapshot");
        let file_type = meta.file_type();
        let is_symlink = file_type.is_symlink();
        let is_file = file_type.is_file();
        let is_dir = file_type.is_dir();
        let contents = if is_file {
            Some(read_fixture(&path))
        } else {
            None
        };
        out.push(DirEntrySnapshot {
            name: entry.file_name().to_string_lossy().into_owned(),
            is_file,
            is_dir,
            is_symlink,
            contents,
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

fn create_staged_bundle(
    staging_dir: &Path,
    bundle_parent: &Path,
    filename: &str,
    data: &[u8],
    chunk_size: u64,
) -> (PathBuf, PathBuf) {
    std::fs::create_dir_all(staging_dir).unwrap();
    std::fs::create_dir_all(bundle_parent).unwrap();
    let src_path = staging_dir.join(filename);
    std::fs::write(&src_path, data).unwrap();
    let summary = split_file(&src_path, bundle_parent, chunk_size, None, |_| {}).unwrap();
    (src_path, summary.bundle_path)
}

fn run_omitted_output_child_case(
    test_name: &str,
    child_cwd: &Path,
    bundle_arg: &Path,
    expected_dest: &Path,
    expect_canonical_spelling: bool,
    original_data: &[u8],
    extra_dirs_to_snapshot: &[&Path],
) {
    const CHILD_ENV: &str = "CHUNKER_DEFAULT_OUT_CHILD";
    const CWD_ENV: &str = "CHUNKER_DEFAULT_OUT_CWD";
    const ARG_ENV: &str = "CHUNKER_DEFAULT_OUT_ARG";
    const EXP_ENV: &str = "CHUNKER_DEFAULT_OUT_EXPECTED";
    const CANON_SPELLING_ENV: &str = "CHUNKER_DEFAULT_OUT_CANON_SPELLING";

    if std::env::var_os(CHILD_ENV).is_some() {
        let cwd = PathBuf::from(std::env::var_os(CWD_ENV).unwrap());
        let arg = PathBuf::from(std::env::var_os(ARG_ENV).unwrap());
        let expected = PathBuf::from(std::env::var_os(EXP_ENV).unwrap());
        let require_canon_spelling = std::env::var(CANON_SPELLING_ENV).unwrap() == "1";

        std::env::set_current_dir(&cwd).expect("child set_current_dir");
        let returned = merge_bundle(&arg, None, false, None, |_| {})
            .expect("omitted-output merge must succeed in child");

        let canon_ret = std::fs::canonicalize(&returned).expect("canonicalize returned dest");
        let canon_exp = std::fs::canonicalize(&expected).expect("canonicalize expected dest");
        assert_eq!(
            canon_ret, canon_exp,
            "{test_name}: returned path must resolve to expected sibling destination"
        );
        if require_canon_spelling {
            assert_eq!(
                returned.as_os_str(),
                canon_exp.as_os_str(),
                "{test_name}: affected form must return canonical absolute path spelling"
            );
        }
        write_stderr_marker(&format!("{test_name}: child completed"));
        return;
    }

    assert_eq!(
        std::fs::symlink_metadata(expected_dest).unwrap_err().kind(),
        ErrorKind::NotFound,
        "{test_name}: expected sibling destination must be absent before merge"
    );

    let pre_snapshots: Vec<(&Path, Vec<DirEntrySnapshot>)> = extra_dirs_to_snapshot
        .iter()
        .map(|d| (*d, snapshot_dir_entries(d)))
        .collect();

    let exe = std::env::current_exe().expect("current_exe for default-output child");
    let out = std::process::Command::new(exe)
        .current_dir(child_cwd)
        .env(CHILD_ENV, "1")
        .env(CWD_ENV, child_cwd)
        .env(ARG_ENV, bundle_arg)
        .env(EXP_ENV, expected_dest)
        .env(
            CANON_SPELLING_ENV,
            if expect_canonical_spelling { "1" } else { "0" },
        )
        .args(["--exact", test_name, "--nocapture"])
        .output()
        .expect("spawn default-output child process");

    let stderr = String::from_utf8_lossy(&out.stderr);
    let expected_marker = format!("{test_name}: child completed");
    assert!(
        out.status.success(),
        "{test_name}: child process failed (status={:?}):\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        stderr
    );
    assert!(
        stderr.contains(&expected_marker),
        "{test_name}: missing child completion marker `{expected_marker}` in stderr:\n{stderr}"
    );

    assert!(
        expected_dest.is_file(),
        "{test_name}: restored sibling file must exist at {}",
        expected_dest.display()
    );
    assert_eq!(read_fixture(expected_dest), original_data);

    for (dir, pre) in pre_snapshots {
        let post = snapshot_dir_entries(dir);
        assert_eq!(
            post,
            pre,
            "{test_name}: directory contents modified inside {}",
            dir.display()
        );
    }

    write_stderr_marker(&format!("{test_name}: completed"));
}

#[test]
fn test_wrapper_default_output_dot_from_bundle() {
    const TEST_NAME: &str = "test_wrapper_default_output_dot_from_bundle";
    if std::env::var_os("CHUNKER_DEFAULT_OUT_CHILD").is_some() {
        run_omitted_output_child_case(
            TEST_NAME,
            Path::new("."),
            Path::new("."),
            Path::new("."),
            true,
            &[],
            &[],
        );
        return;
    }
    let temp = common::make_temp_dir();
    let staging = temp.path().join("src_staging");
    let bundle_parent = temp.path().join("bundle_parent");
    let data = common::seeded_bytes(8101, 2048 + 17);
    let (src_path, bundle) =
        create_staged_bundle(&staging, &bundle_parent, "dot_orig.bin", &data, 1024 * 1024);
    assert!(src_path.is_file());
    let expected_dest = bundle_parent.join("dot_orig.bin");
    run_omitted_output_child_case(
        TEST_NAME,
        &bundle,
        Path::new("."),
        &expected_dest,
        true,
        &data,
        &[&bundle],
    );
    assert_eq!(read_fixture(&src_path), data);
}

#[test]
fn test_wrapper_default_output_dotdot_from_child() {
    const TEST_NAME: &str = "test_wrapper_default_output_dotdot_from_child";
    if std::env::var_os("CHUNKER_DEFAULT_OUT_CHILD").is_some() {
        run_omitted_output_child_case(
            TEST_NAME,
            Path::new("."),
            Path::new(".."),
            Path::new("."),
            true,
            &[],
            &[],
        );
        return;
    }
    let temp = common::make_temp_dir();
    let staging = temp.path().join("src_staging");
    let bundle_parent = temp.path().join("bundle_parent");
    let data = common::seeded_bytes(8102, 2048 + 31);
    let (src_path, bundle) = create_staged_bundle(
        &staging,
        &bundle_parent,
        "dotdot_orig.bin",
        &data,
        1024 * 1024,
    );
    let child = bundle.join("child");
    std::fs::create_dir_all(&child).unwrap();
    let expected_dest = bundle_parent.join("dotdot_orig.bin");
    run_omitted_output_child_case(
        TEST_NAME,
        &child,
        Path::new(".."),
        &expected_dest,
        true,
        &data,
        &[&bundle, &child],
    );
    assert_eq!(read_fixture(&src_path), data);
}

#[test]
fn test_wrapper_default_output_child_dotdot_from_bundle() {
    const TEST_NAME: &str = "test_wrapper_default_output_child_dotdot_from_bundle";
    if std::env::var_os("CHUNKER_DEFAULT_OUT_CHILD").is_some() {
        run_omitted_output_child_case(
            TEST_NAME,
            Path::new("."),
            Path::new("child/.."),
            Path::new("."),
            true,
            &[],
            &[],
        );
        return;
    }
    let temp = common::make_temp_dir();
    let staging = temp.path().join("src_staging");
    let bundle_parent = temp.path().join("bundle_parent");
    let data = common::seeded_bytes(8103, 2048 + 47);
    let (src_path, bundle) = create_staged_bundle(
        &staging,
        &bundle_parent,
        "child_dotdot.bin",
        &data,
        1024 * 1024,
    );
    let child = bundle.join("child");
    std::fs::create_dir_all(&child).unwrap();
    let expected_dest = bundle_parent.join("child_dotdot.bin");
    run_omitted_output_child_case(
        TEST_NAME,
        &bundle,
        &PathBuf::from("child").join(".."),
        &expected_dest,
        true,
        &data,
        &[&bundle, &child],
    );
    assert_eq!(read_fixture(&src_path), data);
}

#[test]
fn test_wrapper_default_output_dotdot_dotdot_from_grandchild() {
    const TEST_NAME: &str = "test_wrapper_default_output_dotdot_dotdot_from_grandchild";
    if std::env::var_os("CHUNKER_DEFAULT_OUT_CHILD").is_some() {
        run_omitted_output_child_case(
            TEST_NAME,
            Path::new("."),
            Path::new("../.."),
            Path::new("."),
            true,
            &[],
            &[],
        );
        return;
    }
    let temp = common::make_temp_dir();
    let staging = temp.path().join("src_staging");
    let bundle_parent = temp.path().join("bundle_parent");
    let data = common::seeded_bytes(8104, 2048 + 59);
    let (src_path, bundle) = create_staged_bundle(
        &staging,
        &bundle_parent,
        "grandchild.bin",
        &data,
        1024 * 1024,
    );
    let child = bundle.join("child");
    let grandchild = child.join("grandchild");
    std::fs::create_dir_all(&grandchild).unwrap();
    let expected_dest = bundle_parent.join("grandchild.bin");
    run_omitted_output_child_case(
        TEST_NAME,
        &grandchild,
        &PathBuf::from("..").join(".."),
        &expected_dest,
        true,
        &data,
        &[&bundle, &child, &grandchild],
    );
    assert_eq!(read_fixture(&src_path), data);
}

#[test]
fn test_wrapper_default_output_empty_core_path_from_bundle() {
    const TEST_NAME: &str = "test_wrapper_default_output_empty_core_path_from_bundle";
    if std::env::var_os("CHUNKER_DEFAULT_OUT_CHILD").is_some() {
        run_omitted_output_child_case(
            TEST_NAME,
            Path::new("."),
            Path::new(""),
            Path::new("."),
            true,
            &[],
            &[],
        );
        return;
    }
    let temp = common::make_temp_dir();
    let staging = temp.path().join("src_staging");
    let bundle_parent = temp.path().join("bundle_parent");
    let data = common::seeded_bytes(8105, 1024 + 73);
    let (src_path, bundle) = create_staged_bundle(
        &staging,
        &bundle_parent,
        "empty_arg.bin",
        &data,
        1024 * 1024,
    );
    let expected_dest = bundle_parent.join("empty_arg.bin");
    run_omitted_output_child_case(
        TEST_NAME,
        &bundle,
        Path::new(""),
        &expected_dest,
        true,
        &data,
        &[&bundle],
    );
    assert_eq!(read_fixture(&src_path), data);
}

enum EmptyBundleOutput {
    Omitted,
    Explicit,
    Member(&'static str),
}

fn run_forced_empty_bundle_case(test_name: &str, output: EmptyBundleOutput) {
    const CHILD: &str = "CHUNKER_FORCE_EMPTY_CHILD";
    const DEST: &str = "CHUNKER_FORCE_EMPTY_DEST";
    let marker = format!("{test_name}: child completed");
    if let Some(child) = std::env::var_os(CHILD) {
        assert_eq!(child, test_name);
        let dest = PathBuf::from(std::env::var_os(DEST).unwrap());
        let arg = match output {
            EmptyBundleOutput::Omitted => None,
            _ => Some(dest.as_path()),
        };
        let mut events = 0;
        let result = merge_bundle(Path::new(""), arg, true, None, |_| events += 1);
        if matches!(output, EmptyBundleOutput::Member(_)) {
            assert_bundle_member_refusal(result, &dest);
            assert_eq!(events, 0);
        } else {
            let returned = result.expect("forced merge from an empty bundle path must succeed");
            assert_eq!(returned.as_os_str(), dest.as_os_str());
        }
        write_stderr_marker(&marker);
        return;
    }

    let temp = common::make_temp_dir();
    let parent = temp.path().join("bundle_parent");
    let data = b"original bytes for forced merge";
    let original = "part-0000.chk";
    let (_, bundle) = create_staged_bundle(
        &temp.path().join("staging"),
        &parent,
        original,
        data,
        1024 * 1024,
    );
    let dest = match output {
        EmptyBundleOutput::Omitted => std::fs::canonicalize(&parent).unwrap().join(original),
        EmptyBundleOutput::Explicit => parent.join(".").join("restored.bin"),
        EmptyBundleOutput::Member(name) => bundle.join(name),
    };
    if !matches!(output, EmptyBundleOutput::Member(_)) {
        std::fs::write(&dest, b"stale destination").unwrap();
    }
    let before = snapshot_dir_entries(&bundle);
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .current_dir(&bundle)
        .env(CHILD, test_name)
        .env(DEST, &dest)
        .args(["--exact", test_name, "--nocapture"])
        .output()
        .expect("spawn forced empty-bundle child");
    let stderr = String::from_utf8_lossy(&child.stderr);
    assert!(
        child.status.success(),
        "{test_name}: child failed ({}):\n{}\n{stderr}",
        child.status,
        String::from_utf8_lossy(&child.stdout)
    );
    assert!(
        stderr.lines().any(|line| line == marker),
        "missing {marker}: {stderr}"
    );
    if !matches!(output, EmptyBundleOutput::Member(_)) {
        assert_eq!(read_fixture(&dest), data);
    }
    assert_eq!(snapshot_dir_entries(&bundle), before);
    assert_eq!(
        std::fs::symlink_metadata(make_tmp_path(&dest))
            .unwrap_err()
            .kind(),
        ErrorKind::NotFound
    );
}

#[test]
fn test_wrapper_force_empty_bundle_omitted_output() {
    run_forced_empty_bundle_case(
        "test_wrapper_force_empty_bundle_omitted_output",
        EmptyBundleOutput::Omitted,
    );
}

#[test]
fn test_wrapper_force_empty_bundle_explicit_output() {
    run_forced_empty_bundle_case(
        "test_wrapper_force_empty_bundle_explicit_output",
        EmptyBundleOutput::Explicit,
    );
}

#[test]
fn test_wrapper_force_empty_bundle_refuses_manifest() {
    run_forced_empty_bundle_case(
        "test_wrapper_force_empty_bundle_refuses_manifest",
        EmptyBundleOutput::Member("manifest.json"),
    );
}

#[test]
fn test_wrapper_force_empty_bundle_refuses_chunk() {
    run_forced_empty_bundle_case(
        "test_wrapper_force_empty_bundle_refuses_chunk",
        EmptyBundleOutput::Member("part-0000.chk"),
    );
}

fn run_spelling_control_child_case(
    test_name: &str,
    child_cwd: &Path,
    bundle_arg: &Path,
    expected_exact: &Path,
    expected_real: &Path,
    original_data: &[u8],
    bundle_dir: &Path,
) {
    const CHILD_ENV: &str = "CHUNKER_SPELLING_CTRL_CHILD";
    const CWD_ENV: &str = "CHUNKER_SPELLING_CWD";
    const ARG_ENV: &str = "CHUNKER_SPELLING_ARG";
    const EXACT_ENV: &str = "CHUNKER_SPELLING_EXACT";
    const REAL_ENV: &str = "CHUNKER_SPELLING_REAL";

    if std::env::var_os(CHILD_ENV).is_some() {
        let cwd = PathBuf::from(std::env::var_os(CWD_ENV).unwrap());
        let arg = PathBuf::from(std::env::var_os(ARG_ENV).unwrap());
        let expected_exact = PathBuf::from(std::env::var_os(EXACT_ENV).unwrap());
        let expected_real = PathBuf::from(std::env::var_os(REAL_ENV).unwrap());

        std::env::set_current_dir(&cwd).expect("child set_current_dir");
        let returned =
            merge_bundle(&arg, None, false, None, |_| {}).expect("control merge must succeed");
        assert_eq!(
            returned.as_os_str(),
            expected_exact.as_os_str(),
            "{test_name}: exact returned spelling changed before canonicalization"
        );
        assert_eq!(
            std::fs::canonicalize(&returned).unwrap(),
            std::fs::canonicalize(&expected_real).unwrap(),
            "{test_name}: canonicalized destination mismatch"
        );
        write_stderr_marker(&format!("{test_name}: child completed"));
        return;
    }

    assert_eq!(
        std::fs::symlink_metadata(expected_real).unwrap_err().kind(),
        ErrorKind::NotFound,
        "{test_name}: expected destination must be absent before merge"
    );
    let pre = snapshot_dir_entries(bundle_dir);

    let exe = std::env::current_exe().expect("current_exe for spelling control");
    let out = std::process::Command::new(&exe)
        .current_dir(child_cwd)
        .env(CHILD_ENV, "1")
        .env(CWD_ENV, child_cwd)
        .env(ARG_ENV, bundle_arg)
        .env(EXACT_ENV, expected_exact)
        .env(REAL_ENV, expected_real)
        .args(["--exact", test_name, "--nocapture"])
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&out.stderr);
    let expected_child_marker = format!("{test_name}: child completed");
    assert!(
        out.status.success(),
        "{test_name}: child failed (status={:?}):\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        stderr
    );
    assert!(
        stderr.contains(&expected_child_marker),
        "{test_name}: missing child completion marker `{expected_child_marker}` in stderr:\n{stderr}"
    );
    assert!(expected_real.is_file());
    assert_eq!(read_fixture(expected_real), original_data);
    assert_eq!(snapshot_dir_entries(bundle_dir), pre);
    write_stderr_marker(&format!("{test_name}: completed"));
}

#[test]
fn test_wrapper_default_output_preserves_bundle_dot_spelling() {
    const TEST_NAME: &str = "test_wrapper_default_output_preserves_bundle_dot_spelling";
    if std::env::var_os("CHUNKER_SPELLING_CTRL_CHILD").is_some() {
        run_spelling_control_child_case(
            TEST_NAME,
            Path::new("."),
            Path::new("."),
            Path::new("."),
            Path::new("."),
            &[],
            Path::new("."),
        );
        return;
    }

    let temp = common::make_temp_dir();
    let staging = temp.path().join("stage_dot");
    let parent = temp.path().join("ctrl_dot_parent");
    let data = common::seeded_bytes(8201, 512);
    let (_, bundle) = create_staged_bundle(&staging, &parent, "dot_ctrl.bin", &data, 1024 * 1024);
    let expected_real = parent.join("dot_ctrl.bin");
    let arg = PathBuf::from("dot_ctrl.bin.chunks").join(".");
    let expected_exact = PathBuf::from(".").join("dot_ctrl.bin");

    run_spelling_control_child_case(
        TEST_NAME,
        &parent,
        &arg,
        &expected_exact,
        &expected_real,
        &data,
        &bundle,
    );
}

#[test]
fn test_wrapper_default_output_preserves_relative_named_spelling() {
    const TEST_NAME: &str = "test_wrapper_default_output_preserves_relative_named_spelling";
    if std::env::var_os("CHUNKER_SPELLING_CTRL_CHILD").is_some() {
        run_spelling_control_child_case(
            TEST_NAME,
            Path::new("."),
            Path::new("."),
            Path::new("."),
            Path::new("."),
            &[],
            Path::new("."),
        );
        return;
    }

    let temp = common::make_temp_dir();
    let staging = temp.path().join("stage_rel");
    let root = temp.path().join("ctrl_rel_root");
    let sub = root.join("sub");
    let data = common::seeded_bytes(8202, 512);
    let (_, bundle) = create_staged_bundle(&staging, &sub, "rel_ctrl.bin", &data, 1024 * 1024);
    let expected_real = sub.join("rel_ctrl.bin");
    let arg = PathBuf::from("sub").join("rel_ctrl.bin.chunks");
    let expected_exact = PathBuf::from("sub").join("rel_ctrl.bin");

    run_spelling_control_child_case(
        TEST_NAME,
        &root,
        &arg,
        &expected_exact,
        &expected_real,
        &data,
        &bundle,
    );
}

#[test]
fn test_wrapper_default_output_preserves_absolute_named_spelling() {
    const TEST_NAME: &str = "test_wrapper_default_output_preserves_absolute_named_spelling";

    // Plain ordinary absolute named bundle (exact non-verbatim/original-prefix spelling preserved).
    {
        let temp = common::make_temp_dir();
        let staging = temp.path().join("stage_abs_plain");
        let parent = temp.path().join("ctrl_abs_parent");
        let data = common::seeded_bytes(8203, 512);
        let (_, bundle) =
            create_staged_bundle(&staging, &parent, "abs_ctrl.bin", &data, 1024 * 1024);
        let expected_dest = parent.join("abs_ctrl.bin");
        assert_eq!(
            std::fs::symlink_metadata(&expected_dest)
                .unwrap_err()
                .kind(),
            ErrorKind::NotFound
        );
        let pre = snapshot_dir_entries(&bundle);

        let returned =
            merge_bundle(&bundle, None, false, None, |_| {}).expect("abs_named merge must succeed");
        assert_eq!(
            returned.as_os_str(),
            expected_dest.as_os_str(),
            "{TEST_NAME}[plain]: absolute returned spelling changed before canonicalization"
        );
        assert_eq!(
            std::fs::canonicalize(&returned).unwrap(),
            std::fs::canonicalize(&expected_dest).unwrap()
        );
        assert_eq!(read_fixture(&expected_dest), data);
        assert_eq!(snapshot_dir_entries(&bundle), pre);
    }

    // Ordinary absolute named bundle containing an internal `hop/..` before the bundle leaf
    // (distinguishes raw SafeParent spelling from canonicalize across Windows, Linux, and macOS).
    {
        let temp = common::make_temp_dir();
        let staging = temp.path().join("stage_abs_hop");
        let parent = temp.path().join("ctrl_abs_hop_parent");
        let data = common::seeded_bytes(8204, 512);
        let (_, bundle) =
            create_staged_bundle(&staging, &parent, "abs_hop.bin", &data, 1024 * 1024);
        let hop = parent.join("hop");
        std::fs::create_dir_all(&hop).unwrap();
        let expected_real = parent.join("abs_hop.bin");
        assert_eq!(
            std::fs::symlink_metadata(&expected_real)
                .unwrap_err()
                .kind(),
            ErrorKind::NotFound
        );
        let pre = snapshot_dir_entries(&bundle);

        let noncanon_abs_bundle = parent.join("hop").join("..").join("abs_hop.bin.chunks");
        let expected_exact = parent.join("hop").join("..").join("abs_hop.bin");
        assert!(noncanon_abs_bundle.is_absolute());

        let returned = merge_bundle(&noncanon_abs_bundle, None, false, None, |_| {})
            .expect("noncanon abs_named merge must succeed");
        assert_eq!(
            returned.as_os_str(),
            expected_exact.as_os_str(),
            "{TEST_NAME}[hop]: exact non-canonical absolute spelling changed before canonicalization"
        );
        assert_eq!(
            std::fs::canonicalize(&returned).unwrap(),
            std::fs::canonicalize(&expected_real).unwrap()
        );
        assert_eq!(read_fixture(&expected_real), data);
        assert_eq!(snapshot_dir_entries(&bundle), pre);
    }

    write_stderr_marker(&format!("{TEST_NAME}: completed"));
}

#[test]
fn test_wrapper_default_output_intermediate_link_dotdot() {
    const TEST_NAME: &str = "test_wrapper_default_output_intermediate_link_dotdot";
    if std::env::var_os("CHUNKER_DEFAULT_OUT_CHILD").is_some() {
        run_omitted_output_child_case(
            TEST_NAME,
            Path::new("."),
            Path::new("link/.."),
            Path::new("."),
            true,
            &[],
            &[],
        );
        return;
    }

    let temp = common::make_temp_dir();

    // Real target bundle with child directory; symlink/junction points to real_bundle/child.
    let real_staging = temp.path().join("real_staging");
    let real_parent = temp.path().join("real_area");
    let real_data = common::seeded_bytes(8301, 1500);
    let (_, real_bundle) = create_staged_bundle(
        &real_staging,
        &real_parent,
        "real_target.bin",
        &real_data,
        1024 * 1024,
    );
    let real_child = real_bundle.join("child");
    std::fs::create_dir_all(&real_child).unwrap();

    // Distinct decoy bundle where `link` lives: lexical collapse would open decoy_wrong.bin here!
    let decoy_staging = temp.path().join("decoy_staging");
    let decoy_parent = temp.path().join("decoy_area");
    let decoy_data = common::seeded_bytes(8302, 1500);
    let (_, decoy_bundle) = create_staged_bundle(
        &decoy_staging,
        &decoy_parent,
        "decoy_wrong.bin",
        &decoy_data,
        1024 * 1024,
    );
    let link_path = decoy_bundle.join("link");

    #[cfg(windows)]
    let (expected_dest, expected_data, untouched_other_dest, untouched_other_wrong) = {
        create_dir_junction(&real_child, &link_path);
        // Win32 normalizes `link\..` before crossing the junction, so Windows opens `decoy_bundle`.
        (
            decoy_parent.join("decoy_wrong.bin"),
            decoy_data,
            real_parent.join("real_target.bin"),
            real_parent.join("decoy_wrong.bin"),
        )
    };
    #[cfg(unix)]
    let (expected_dest, expected_data, untouched_other_dest, untouched_other_wrong) = {
        if !probe_symlink_kind_1314(temp.path(), TEST_NAME, create_dir_symlink, true) {
            return;
        }
        create_dir_symlink(&real_child, &link_path)
            .expect("directory symlink creation must succeed on Unix");
        // POSIX resolves `link` before `..`, so Unix opens `real_bundle`.
        (
            real_parent.join("real_target.bin"),
            real_data,
            decoy_parent.join("decoy_wrong.bin"),
            decoy_parent.join("real_target.bin"),
        )
    };

    assert_eq!(
        std::fs::symlink_metadata(&untouched_other_dest)
            .unwrap_err()
            .kind(),
        ErrorKind::NotFound
    );
    assert_eq!(
        std::fs::symlink_metadata(&untouched_other_wrong)
            .unwrap_err()
            .kind(),
        ErrorKind::NotFound
    );

    run_omitted_output_child_case(
        TEST_NAME,
        &decoy_bundle,
        &PathBuf::from("link").join(".."),
        &expected_dest,
        true,
        &expected_data,
        &[&decoy_bundle, &real_bundle, &real_child],
    );

    assert_eq!(
        std::fs::symlink_metadata(&untouched_other_dest)
            .unwrap_err()
            .kind(),
        ErrorKind::NotFound,
        "{TEST_NAME}: non-selected bundle must not be merged"
    );
    assert_eq!(
        std::fs::symlink_metadata(&untouched_other_wrong)
            .unwrap_err()
            .kind(),
        ErrorKind::NotFound,
        "{TEST_NAME}: output must not be placed beside non-selected parent"
    );
}

#[test]
fn test_wrapper_default_output_dot_force_overwrites_sibling_not_member() {
    const TEST_NAME: &str = "test_wrapper_default_output_dot_force_overwrites_sibling_not_member";
    if let Ok(cwd_os) = std::env::var("CHUNKER_FORCE_DOT_CWD") {
        let cwd = PathBuf::from(cwd_os);
        let expected = PathBuf::from(std::env::var_os("CHUNKER_FORCE_DOT_EXPECTED").unwrap());
        std::env::set_current_dir(&cwd).expect("child set_current_dir");
        let returned = merge_bundle(Path::new("."), None, true, None, |_| {})
            .expect("forced omitted-output merge of . must target sibling, not bundle member");
        let canon_exp = std::fs::canonicalize(&expected).unwrap();
        assert_eq!(returned.as_os_str(), canon_exp.as_os_str());
        assert_eq!(std::fs::canonicalize(&returned).unwrap(), canon_exp);
        write_stderr_marker(&format!("{TEST_NAME}: child completed"));
        return;
    }

    let temp = common::make_temp_dir();
    let staging = temp.path().join("src_staging");
    let bundle_parent = temp.path().join("bundle_parent");
    let data = common::seeded_bytes(8401, 1024 + 99);
    // Use "part-0000.chk" as the original filename: if `.` targeted inside the bundle,
    // --force member protection would reject it; targeting beside the bundle succeeds.
    let (_, bundle) = create_staged_bundle(
        &staging,
        &bundle_parent,
        "part-0000.chk",
        &data,
        1024 * 1024,
    );
    let sibling_dest = bundle_parent.join("part-0000.chk");
    std::fs::write(&sibling_dest, b"stale corrupt sibling file").unwrap();

    let pre_bundle = snapshot_dir_entries(&bundle);
    let exe = std::env::current_exe().unwrap();
    let out = std::process::Command::new(exe)
        .current_dir(&bundle)
        .env("CHUNKER_FORCE_DOT_CWD", &bundle)
        .env("CHUNKER_FORCE_DOT_EXPECTED", &sibling_dest)
        .args(["--exact", TEST_NAME, "--nocapture"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "{TEST_NAME}: child failed (status={:?}):\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        stderr
    );
    assert!(stderr.contains(&format!("{TEST_NAME}: child completed")));
    assert_eq!(read_fixture(&sibling_dest), data);
    assert_eq!(snapshot_dir_entries(&bundle), pre_bundle);
    write_stderr_marker(&format!("{TEST_NAME}: completed"));
}

#[cfg(windows)]
fn derive_windows_drive_letter(path: &Path) -> char {
    let canon = std::fs::canonicalize(path).expect("canonicalize Windows fixture path");
    match canon.components().next() {
        Some(std::path::Component::Prefix(prefix)) => match prefix.kind() {
            std::path::Prefix::Disk(drive) | std::path::Prefix::VerbatimDisk(drive) => {
                drive as char
            }
            other => panic!(
                "fixture {} is not local drive-backed: {other:?}",
                path.display()
            ),
        },
        other => panic!(
            "unexpected canonical prefix for fixture {}: {other:?}",
            path.display()
        ),
    }
}

#[cfg(windows)]
#[test]
fn test_wrapper_default_output_drive_relative_force_controls() {
    const TEST_NAME: &str = "test_wrapper_default_output_drive_relative_force_controls";
    if let Ok(bundle_os) = std::env::var("CHUNKER_FORCE_DRIVE_BUNDLE") {
        let bundle = PathBuf::from(&bundle_os);
        let sibling_dest = PathBuf::from(std::env::var_os("CHUNKER_FORCE_DRIVE_EXPECTED").unwrap());
        let drive = std::env::var("CHUNKER_FORCE_DRIVE_LETTER")
            .unwrap()
            .chars()
            .next()
            .unwrap();
        let dot_suffix = std::env::var("CHUNKER_FORCE_DRIVE_SUFFIX").unwrap();
        let bundle_arg = format!("{drive}:{dot_suffix}");
        let expected_data = read_fixture(&PathBuf::from(
            std::env::var_os("CHUNKER_FORCE_DRIVE_SRC_FILE").unwrap(),
        ));

        std::env::set_current_dir(&bundle).expect("child set_current_dir to bundle");
        let pre_bundle = snapshot_dir_entries(&bundle);

        // 1. Omitted output with force=true replaces sibling matching canonical member name.
        std::fs::write(
            &sibling_dest,
            b"stale corrupt sibling before bare drive merge",
        )
        .unwrap();
        let returned = merge_bundle(Path::new(&bundle_arg), None, true, None, |_| {})
            .unwrap_or_else(|e| {
                panic!("forced omitted-output merge of `{bundle_arg}` must target sibling: {e}")
            });
        let canon_exp = std::fs::canonicalize(&sibling_dest).unwrap();
        assert_eq!(returned.as_os_str(), canon_exp.as_os_str());
        assert_eq!(std::fs::canonicalize(&returned).unwrap(), canon_exp);
        assert_eq!(read_fixture(&sibling_dest), expected_data);
        assert_eq!(snapshot_dir_entries(&bundle), pre_bundle);

        // 2. Explicit drive-relative output targeting exact real member inside bundle is refused.
        let explicit_member = format!("{drive}:part-0000.chk");
        let err_exact = merge_bundle(
            Path::new(&bundle_arg),
            Some(Path::new(&explicit_member)),
            true,
            None,
            |_| {},
        )
        .expect_err("explicit drive-relative output targeting member must be refused");
        assert!(
            matches!(err_exact, ChunkerError::InvalidArgument(_)),
            "expected InvalidArgument for `{explicit_member}`, got {err_exact:?}"
        );
        assert_eq!(snapshot_dir_entries(&bundle), pre_bundle);

        // 3. Alternate-case spelling inside a confirmed case-insensitive bundle is also refused.
        if bundle_supports_case_insensitive_lookup(&bundle, TEST_NAME) {
            let explicit_alt_case = format!("{drive}:PART-0000.CHK");
            let err_alt = merge_bundle(
                Path::new(&bundle_arg),
                Some(Path::new(&explicit_alt_case)),
                true,
                None,
                |_| {},
            )
            .expect_err("explicit drive-relative alternate-case member must be refused");
            assert!(
                matches!(err_alt, ChunkerError::InvalidArgument(_)),
                "expected InvalidArgument for `{explicit_alt_case}`, got {err_alt:?}"
            );
            assert_eq!(snapshot_dir_entries(&bundle), pre_bundle);
        }

        write_stderr_marker(&format!("{TEST_NAME}: child ({bundle_arg}) completed"));
        return;
    }

    for dot_suffix in ["", "."] {
        let temp = common::make_temp_dir();
        let staging = temp.path().join("src_staging");
        let bundle_parent = temp.path().join("bundle_parent");
        let data = common::seeded_bytes(8402, 1024 + 137);
        let (src_file, bundle) = create_staged_bundle(
            &staging,
            &bundle_parent,
            "part-0000.chk",
            &data,
            1024 * 1024,
        );
        let sibling_dest = bundle_parent.join("part-0000.chk");
        let drive = derive_windows_drive_letter(&bundle);
        let pre_bundle = snapshot_dir_entries(&bundle);

        let exe = std::env::current_exe().unwrap();
        let out = std::process::Command::new(exe)
            .current_dir(&bundle)
            .env("CHUNKER_FORCE_DRIVE_BUNDLE", &bundle)
            .env("CHUNKER_FORCE_DRIVE_EXPECTED", &sibling_dest)
            .env("CHUNKER_FORCE_DRIVE_LETTER", drive.to_string())
            .env("CHUNKER_FORCE_DRIVE_SUFFIX", dot_suffix)
            .env("CHUNKER_FORCE_DRIVE_SRC_FILE", &src_file)
            .args(["--exact", TEST_NAME, "--nocapture"])
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "{TEST_NAME} (suffix `{dot_suffix}`): child failed (status={:?}):\nstdout:\n{}\nstderr:\n{}",
            out.status.code(),
            String::from_utf8_lossy(&out.stdout),
            stderr
        );
        assert!(stderr.contains(&format!(
            "{TEST_NAME}: child ({drive}:{dot_suffix}) completed"
        )));
        assert_eq!(read_fixture(&sibling_dest), data);
        assert_eq!(snapshot_dir_entries(&bundle), pre_bundle);
    }
    write_stderr_marker(&format!("{TEST_NAME}: completed"));
}
