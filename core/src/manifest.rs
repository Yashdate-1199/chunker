use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::ChunkerError;
use crate::guard::TmpFileGuard;
use crate::security::{make_tmp_path, safe_parent, validate_plain_filename};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct OriginalFileInfo {
    pub name: String,
    pub size_bytes: u64,
    pub blake3: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ChunkInfo {
    pub index: usize,
    pub file_name: String,
    pub size_bytes: u64,
    pub blake3: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub version: u32,
    pub hash_algorithm: String,
    pub original_file: OriginalFileInfo,
    pub chunk_size_bytes: u64,
    pub total_chunks: usize,
    pub chunks: Vec<ChunkInfo>,
}

/// Validates that `hash` is a 64-character lowercase hex BLAKE3 string.
pub fn validate_hex_hash(hash: &str) -> Result<(), ChunkerError> {
    if hash.len() != 64
        || !hash
            .chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
    {
        return Err(ChunkerError::InvalidManifest(format!(
            "Invalid BLAKE3 hash (must be 64-character lowercase hex): {hash}"
        )));
    }
    Ok(())
}

/// Validates that a `Manifest` satisfies all structural and cryptographic consistency rules.
pub fn validate_manifest(m: &Manifest) -> Result<(), ChunkerError> {
    validate_plain_filename(&m.original_file.name)?;
    if m.version != 1 || m.hash_algorithm != "blake3" {
        return Err(ChunkerError::InvalidManifest(
            "Unsupported version or hash algorithm".into(),
        ));
    }
    validate_hex_hash(&m.original_file.blake3)?;
    if m.total_chunks != m.chunks.len() {
        return Err(ChunkerError::InvalidManifest(
            "total_chunks does not match chunks array length".into(),
        ));
    }

    if m.chunk_size_bytes == 0 {
        return Err(ChunkerError::InvalidManifest(
            "chunk_size_bytes must be positive".into(),
        ));
    }
    if m.original_file.size_bytes == 0 {
        if m.total_chunks != 0 || !m.chunks.is_empty() {
            return Err(ChunkerError::InvalidManifest(
                "0-byte file must have 0 chunks".into(),
            ));
        }
        if m.original_file.blake3 != blake3::hash(b"").to_hex().as_str() {
            return Err(ChunkerError::InvalidManifest(
                "Incorrect empty-file hash".into(),
            ));
        }
        return Ok(());
    }

    let mut running_sum: u64 = 0;
    for (i, chunk) in m.chunks.iter().enumerate() {
        if chunk.index != i {
            return Err(ChunkerError::InvalidManifest(format!(
                "Chunk index gap at {i}"
            )));
        }
        validate_hex_hash(&chunk.blake3)?;
        let expected_name = canonical_chunk_filename(i);
        if chunk.file_name != expected_name {
            return Err(ChunkerError::InvalidManifest(format!(
                "Chunk filename mismatch: expected {expected_name}, got {}",
                chunk.file_name
            )));
        }

        if i < m.total_chunks - 1 {
            if chunk.size_bytes != m.chunk_size_bytes {
                return Err(ChunkerError::InvalidManifest(format!(
                    "Non-final chunk {i} does not match chunk_size_bytes"
                )));
            }
        } else if chunk.size_bytes == 0 || chunk.size_bytes > m.chunk_size_bytes {
            return Err(ChunkerError::InvalidManifest(format!(
                "Invalid final chunk size: {}",
                chunk.size_bytes
            )));
        }

        running_sum = running_sum
            .checked_add(chunk.size_bytes)
            .ok_or_else(|| ChunkerError::InvalidManifest("Chunk size sum overflowed u64".into()))?;
    }

    if running_sum != m.original_file.size_bytes {
        return Err(ChunkerError::InvalidManifest(format!(
            "Sum of chunk sizes ({running_sum}) does not match original_file.size_bytes ({})",
            m.original_file.size_bytes
        )));
    }

    Ok(())
}

pub(crate) const MAX_MANIFEST_BYTES: u64 = 32 * 1024 * 1024;

pub(crate) fn manifest_size_limit_error() -> ChunkerError {
    ChunkerError::InvalidManifest(format!(
        "Manifest exceeds the {MAX_MANIFEST_BYTES}-byte size limit"
    ))
}

pub(crate) fn write_canonical_chunk_filename(out: &mut String, index: usize) {
    use std::fmt::Write as _;
    out.clear();
    let _ = write!(out, "part-{index:04}.chk");
}

pub(crate) fn canonical_chunk_filename(index: usize) -> String {
    let mut name = String::with_capacity(13);
    write_canonical_chunk_filename(&mut name, index);
    name
}

fn map_serde_error(e: serde_json::Error) -> ChunkerError {
    if e.is_io() {
        ChunkerError::Io(e.into())
    } else {
        ChunkerError::Manifest(e)
    }
}

struct BoundedManifestReader<R> {
    inner: R,
    bytes_read: u64,
    limit: u64,
    exceeded: std::rc::Rc<std::cell::Cell<bool>>,
}

impl<R: std::io::Read> std::io::Read for BoundedManifestReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.exceeded.get() {
            return Err(std::io::Error::other("manifest exceeded size limit"));
        }
        if buf.is_empty() {
            return Ok(0);
        }

        if self.bytes_read >= self.limit {
            let mut probe = [0u8; 1];
            loop {
                match self.inner.read(&mut probe) {
                    Ok(0) => return Ok(0),
                    Ok(_) => {
                        self.exceeded.set(true);
                        return Err(std::io::Error::other("manifest exceeded size limit"));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                }
            }
        }

        let remaining = (self.limit - self.bytes_read).min(buf.len() as u64) as usize;
        loop {
            match self.inner.read(&mut buf[..remaining]) {
                Ok(n) => {
                    self.bytes_read += n as u64;
                    return Ok(n);
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
    }
}

pub(crate) fn parse_manifest_with_limit<R: std::io::Read>(
    reader: R,
    reported_len: Option<u64>,
    limit: u64,
) -> Result<Manifest, ChunkerError> {
    if reported_len.is_some_and(|len| len > limit) {
        return Err(manifest_size_limit_error());
    }

    let exceeded = std::rc::Rc::new(std::cell::Cell::new(false));
    let bounded = BoundedManifestReader {
        inner: reader,
        bytes_read: 0,
        limit,
        exceeded: std::rc::Rc::clone(&exceeded),
    };
    let buf_reader = std::io::BufReader::new(bounded);
    let res = serde_json::from_reader(buf_reader);
    if exceeded.get() {
        return Err(manifest_size_limit_error());
    }
    res.map_err(map_serde_error)
}

#[allow(dead_code)]
fn parse_manifest<R: std::io::Read>(reader: R) -> Result<Manifest, ChunkerError> {
    parse_manifest_with_limit(reader, None, MAX_MANIFEST_BYTES)
}

fn decimal_len(n: u64) -> u64 {
    if n == 0 { 1 } else { u64::from(n.ilog10()) + 1 }
}

fn add_size_checked(total: &mut u64, add: u64, limit: u64) -> Result<(), ChunkerError> {
    *total = total
        .checked_add(add)
        .ok_or_else(manifest_size_limit_error)?;
    if *total > limit {
        return Err(manifest_size_limit_error());
    }
    Ok(())
}

pub(crate) fn predict_manifest_json_size_with_limit(
    original_filename: &str,
    expected_size: u64,
    chunk_size: u64,
    limit: u64,
) -> Result<u64, ChunkerError> {
    if chunk_size == 0 {
        return Err(ChunkerError::InvalidArgument(
            "chunk_size must be positive".into(),
        ));
    }

    let json_name = serde_json::to_string(original_filename).map_err(ChunkerError::Manifest)?;
    let total_chunks_u64 = if expected_size == 0 {
        0
    } else {
        expected_size.div_ceil(chunk_size)
    };

    const HEADER_FIXED: u64 = (b"{\n".len()
        + b"  \"version\": 1,\n".len()
        + b"  \"hash_algorithm\": \"blake3\",\n".len()
        + b"  \"original_file\": {\n".len()
        + b"    \"name\": ".len()
        + b",\n".len()
        + b"    \"size_bytes\": ".len()
        + b",\n".len()
        + b"    \"blake3\": \"".len()
        + 64
        + b"\"\n".len()
        + b"  },\n".len()
        + b"  \"chunk_size_bytes\": ".len()
        + b",\n".len()
        + b"  \"total_chunks\": ".len()
        + b",\n".len()
        + b"  \"chunks\": ".len()) as u64;

    let mut total: u64 = 0;
    add_size_checked(&mut total, HEADER_FIXED, limit)?;
    add_size_checked(&mut total, json_name.len() as u64, limit)?;
    add_size_checked(&mut total, decimal_len(expected_size), limit)?;
    add_size_checked(&mut total, decimal_len(chunk_size), limit)?;
    add_size_checked(&mut total, decimal_len(total_chunks_u64), limit)?;

    if total_chunks_u64 == 0 {
        add_size_checked(&mut total, b"[]\n}".len() as u64, limit)?;
        return Ok(total);
    }

    let total_chunks =
        usize::try_from(total_chunks_u64).map_err(|_| manifest_size_limit_error())?;
    add_size_checked(&mut total, b"[\n".len() as u64, limit)?;

    const CHUNK_FIXED: u64 = (b"    {\n".len()
        + b"      \"index\": ".len()
        + b",\n".len()
        + b"      \"file_name\": \"".len()
        + b"\",\n".len()
        + b"      \"size_bytes\": ".len()
        + b",\n".len()
        + b"      \"blake3\": \"".len()
        + 64
        + b"\"\n".len()
        + b"    }".len()) as u64;

    let full_chunk_digits = decimal_len(chunk_size);
    let final_chunk_size = {
        let rem = expected_size % chunk_size;
        if rem == 0 { chunk_size } else { rem }
    };
    let final_chunk_digits = decimal_len(final_chunk_size);
    let mut name_buf = String::with_capacity(16);

    for i in 0..total_chunks {
        write_canonical_chunk_filename(&mut name_buf, i);
        let size_digits = if i + 1 == total_chunks {
            final_chunk_digits
        } else {
            full_chunk_digits
        };
        let trailing = if i + 1 == total_chunks {
            b"\n".len()
        } else {
            b",\n".len()
        } as u64;

        let entry_len = CHUNK_FIXED
            .checked_add(decimal_len(i as u64))
            .and_then(|v| v.checked_add(name_buf.len() as u64))
            .and_then(|v| v.checked_add(size_digits))
            .and_then(|v| v.checked_add(trailing))
            .ok_or_else(manifest_size_limit_error)?;
        add_size_checked(&mut total, entry_len, limit)?;
    }

    add_size_checked(&mut total, b"  ]\n}".len() as u64, limit)?;
    Ok(total)
}

/// Resolves a path that may point either to a bundle directory or directly to `manifest.json`.
/// Returns `(bundle_dir, manifest_path)`.
pub fn resolve_bundle_and_manifest(path: &Path) -> Result<(PathBuf, PathBuf), ChunkerError> {
    let path = if path.as_os_str().is_empty() {
        Path::new(".")
    } else {
        path
    };

    if path.is_dir() {
        let manifest_path = path.join("manifest.json");
        let bundle_dir = path.to_path_buf();
        Ok((bundle_dir, manifest_path))
    } else if path.is_file() || path.file_name().and_then(|n| n.to_str()) == Some("manifest.json") {
        // Any existing file path (or non-directory path named "manifest.json") is treated as a manifest.
        // Note: treating any arbitrary existing file as a manifest is known behavior kept for a later spec decision.
        let manifest_path = path.to_path_buf();
        let bundle_dir = safe_parent(path).to_path_buf();
        Ok((bundle_dir, manifest_path))
    } else {
        let manifest_path = path.join("manifest.json");
        let bundle_dir = path.to_path_buf();
        Ok((bundle_dir, manifest_path))
    }
}

/// Loads and validates a manifest from either a bundle directory or a direct manifest path.
pub fn load_manifest(path: &Path) -> Result<Manifest, ChunkerError> {
    let (_, manifest_path) = resolve_bundle_and_manifest(path)?;
    let file = std::fs::File::open(&manifest_path)?;
    let reported_len = file.metadata()?.len();
    let manifest = parse_manifest_with_limit(file, Some(reported_len), MAX_MANIFEST_BYTES)?;
    validate_manifest(&manifest)?;
    Ok(manifest)
}

struct BoundedManifestWriter<W> {
    inner: W,
    bytes_written: u64,
    limit: u64,
    exceeded: bool,
}

impl<W: Write> BoundedManifestWriter<W> {
    fn new(inner: W, limit: u64) -> Self {
        Self {
            inner,
            bytes_written: 0,
            limit,
            exceeded: false,
        }
    }
}

impl<W: Write> Write for BoundedManifestWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let remaining = self.limit.saturating_sub(self.bytes_written);
        if (buf.len() as u64) > remaining {
            self.exceeded = true;
            return Err(std::io::Error::other("manifest exceeded size limit"));
        }
        let n = self.inner.write(buf)?;
        self.bytes_written += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

fn write_manifest_pretty_with_limit<W: Write>(
    writer: W,
    manifest: &Manifest,
    limit: u64,
) -> Result<(), ChunkerError> {
    let mut bounded = BoundedManifestWriter::new(writer, limit);
    let res = serde_json::to_writer_pretty(&mut bounded, manifest);
    if bounded.exceeded {
        return Err(manifest_size_limit_error());
    }
    res.map_err(map_serde_error)?;
    bounded.flush()?;
    Ok(())
}

/// Atomically writes a validated manifest into `bundle_dir`.
///
/// Writes to `manifest.json.tmp` guarded by `TmpFileGuard`, flushes via `sync_all()`,
/// closes the file handle, renames to `manifest.json`, and disarms the guard.
pub fn save_manifest_atomic(
    bundle_dir: &Path,
    manifest: &Manifest,
) -> Result<PathBuf, ChunkerError> {
    save_manifest_atomic_with_limit(bundle_dir, manifest, MAX_MANIFEST_BYTES)
}

pub(crate) fn save_manifest_atomic_with_limit(
    bundle_dir: &Path,
    manifest: &Manifest,
    limit: u64,
) -> Result<PathBuf, ChunkerError> {
    let (tmp_path, mut guard) = prepare_manifest_with_limit(bundle_dir, manifest, limit)?;
    let manifest_path = bundle_dir.join("manifest.json");
    std::fs::rename(tmp_path, &manifest_path)?;
    guard.disarm();
    Ok(manifest_path)
}

/// Return a closed, synced manifest whose caller owns publication or cleanup.
pub(crate) fn prepare_manifest_with_limit(
    bundle_dir: &Path,
    manifest: &Manifest,
    limit: u64,
) -> Result<(PathBuf, TmpFileGuard), ChunkerError> {
    prepare_manifest_with_sync(bundle_dir, manifest, limit, std::fs::File::sync_all)
}

pub(crate) fn prepare_manifest_with_sync(
    bundle_dir: &Path,
    manifest: &Manifest,
    limit: u64,
    sync: impl FnOnce(&std::fs::File) -> std::io::Result<()>,
) -> Result<(PathBuf, TmpFileGuard), ChunkerError> {
    validate_manifest(manifest)?;

    let manifest_path = bundle_dir.join("manifest.json");
    let tmp_path = make_tmp_path(&manifest_path);

    // Guard declared FIRST
    let mut guard = TmpFileGuard::empty();

    // Write through BufWriter, sync underlying file, and drop handle before rename
    {
        let file = match std::fs::OpenOptions::new()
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
        let mut writer = std::io::BufWriter::new(file);
        write_manifest_pretty_with_limit(&mut writer, manifest, limit)?;
        let file = writer.into_inner().map_err(|e| e.into_error())?;
        sync(&file)?;
        drop(file);
    }

    Ok((tmp_path, guard))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FailingReader {
        initial: &'static [u8],
        delivered: bool,
    }

    impl std::io::Read for FailingReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if !self.delivered {
                let n = self.initial.len().min(buf.len());
                buf[..n].copy_from_slice(&self.initial[..n]);
                self.delivered = true;
                Ok(n)
            } else {
                Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "simulated read error",
                ))
            }
        }
    }

    #[test]
    fn test_parse_manifest_propagates_io_error() {
        let reader = FailingReader {
            initial: b"{\"version\": 1, ",
            delivered: false,
        };
        let res = parse_manifest(reader);
        assert!(
            matches!(res, Err(ChunkerError::Io(_))),
            "Expected ChunkerError::Io, got {:?}",
            res
        );
    }

    fn expected_limit_error_message() -> String {
        format!("Invalid manifest: Manifest exceeds the {MAX_MANIFEST_BYTES}-byte size limit")
    }

    fn dummy_hex(byte: u8) -> String {
        format!("{byte:02x}").repeat(32)
    }

    fn build_sample_manifest(name: &str, expected_size: u64, chunk_size: u64) -> Manifest {
        let total_chunks = if expected_size == 0 {
            0
        } else {
            usize::try_from(expected_size.div_ceil(chunk_size)).unwrap()
        };
        let mut chunks = Vec::with_capacity(total_chunks);
        for i in 0..total_chunks {
            let size_bytes = if i + 1 == total_chunks {
                let rem = expected_size % chunk_size;
                if rem == 0 { chunk_size } else { rem }
            } else {
                chunk_size
            };
            chunks.push(ChunkInfo {
                index: i,
                file_name: canonical_chunk_filename(i),
                size_bytes,
                blake3: dummy_hex((i % 250 + 2) as u8),
            });
        }
        Manifest {
            version: 1,
            hash_algorithm: "blake3".into(),
            original_file: OriginalFileInfo {
                name: name.into(),
                size_bytes: expected_size,
                blake3: if expected_size == 0 {
                    blake3::hash(b"").to_hex().to_string()
                } else {
                    dummy_hex(1)
                },
            },
            chunk_size_bytes: chunk_size,
            total_chunks,
            chunks,
        }
    }

    struct StrictZeroReadReader;

    impl std::io::Read for StrictZeroReadReader {
        fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
            panic!("reader must not be read when metadata length already exceeds limit");
        }
    }

    struct RecordingReader {
        data: Vec<u8>,
        pos: usize,
        requested_lens: Vec<usize>,
        max_calls: usize,
        inject_error_at_eof: Option<(std::io::ErrorKind, &'static str)>,
    }

    impl RecordingReader {
        fn new(data: Vec<u8>, max_calls: usize) -> Self {
            Self {
                data,
                pos: 0,
                requested_lens: Vec::new(),
                max_calls,
                inject_error_at_eof: None,
            }
        }
    }

    impl std::io::Read for RecordingReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            assert!(
                self.requested_lens.len() < self.max_calls,
                "RecordingReader exceeded max_calls ({})",
                self.max_calls
            );
            self.requested_lens.push(buf.len());
            if self.pos >= self.data.len() {
                if let Some((kind, msg)) = self.inject_error_at_eof.take() {
                    return Err(std::io::Error::new(kind, msg));
                }
                return Ok(0);
            }
            let remaining = self.data.len() - self.pos;
            let to_copy = remaining.min(buf.len());
            buf[..to_copy].copy_from_slice(&self.data[self.pos..self.pos + to_copy]);
            self.pos += to_copy;
            Ok(to_copy)
        }
    }

    struct SpyWriter {
        buf: Vec<u8>,
        hard_cap: usize,
    }

    impl SpyWriter {
        fn new(hard_cap: usize) -> Self {
            Self {
                buf: Vec::new(),
                hard_cap,
            }
        }
    }

    impl Write for SpyWriter {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            let next_len = self.buf.len() + data.len();
            assert!(
                next_len <= self.hard_cap,
                "SpyWriter received {next_len} total bytes, exceeding hard_cap {}",
                self.hard_cap
            );
            self.buf.extend_from_slice(data);
            Ok(data.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn read_bytes_from_file(path: &Path) -> Vec<u8> {
        use std::io::Read;
        let mut f = std::fs::File::open(path).unwrap();
        let mut out = Vec::new();
        f.read_to_end(&mut out).unwrap();
        out
    }

    #[test]
    fn test_manifest_size_limit_error_format() {
        assert_eq!(MAX_MANIFEST_BYTES, 32 * 1024 * 1024);
        assert_eq!(MAX_MANIFEST_BYTES, 33_554_432);
        let err = manifest_size_limit_error();
        assert!(matches!(err, ChunkerError::InvalidManifest(_)));
        assert_eq!(err.to_string(), expected_limit_error_message());
    }

    #[test]
    fn test_canonical_chunk_filename_formatting() {
        assert_eq!(canonical_chunk_filename(0), "part-0000.chk");
        assert_eq!(canonical_chunk_filename(9_999), "part-9999.chk");
        assert_eq!(canonical_chunk_filename(10_000), "part-10000.chk");
    }

    #[test]
    fn test_parse_manifest_with_limit_metadata_oversize_makes_zero_reads() {
        let res = parse_manifest_with_limit(StrictZeroReadReader, Some(501), 500);
        match res {
            Err(ref err @ ChunkerError::InvalidManifest(_)) => {
                assert_eq!(err.to_string(), expected_limit_error_message());
            }
            other => panic!("expected InvalidManifest, got {other:?}"),
        }
    }

    #[test]
    fn test_parse_manifest_with_limit_exact_and_trailing_whitespace_boundaries() {
        let manifest = build_sample_manifest("sample.bin", 150, 100);
        let json_bytes = serde_json::to_vec_pretty(&manifest).unwrap();
        let exact_len = json_bytes.len() as u64;

        // 1. Strictly below limit
        let mut under_reader = RecordingReader::new(json_bytes.clone(), 8);
        let parsed = parse_manifest_with_limit(&mut under_reader, Some(exact_len), exact_len + 1)
            .expect("under-limit manifest must parse");
        assert_eq!(parsed, manifest);
        assert_eq!(under_reader.pos, json_bytes.len());

        // 2. Exact at limit: BufReader must ask for at most `exact_len`, then 1-byte probe returns 0
        let mut exact_reader = RecordingReader::new(json_bytes.clone(), 8);
        let parsed = parse_manifest_with_limit(&mut exact_reader, Some(exact_len), exact_len)
            .expect("exact-limit manifest must parse");
        assert_eq!(parsed, manifest);
        assert_eq!(exact_reader.pos, json_bytes.len());
        assert_eq!(exact_reader.requested_lens, vec![json_bytes.len(), 1]);

        // 3. Valid JSON prefix of exact_len + 1 trailing whitespace byte, with smaller reported_len (growth)
        let mut grown_bytes = json_bytes.clone();
        grown_bytes.push(b'\n');
        let mut grown_reader = RecordingReader::new(grown_bytes, 8);
        let res = parse_manifest_with_limit(&mut grown_reader, Some(exact_len), exact_len);
        match res {
            Err(ref err @ ChunkerError::InvalidManifest(_)) => {
                assert_eq!(err.to_string(), expected_limit_error_message());
            }
            other => panic!("expected InvalidManifest for +1 trailing whitespace, got {other:?}"),
        }
        assert_eq!(grown_reader.pos, json_bytes.len() + 1);
        assert_eq!(grown_reader.requested_lens, vec![json_bytes.len(), 1]);

        // 4. Limit strictly shorter than valid JSON (`exact_len - 1`)
        let mut short_limit_reader = RecordingReader::new(json_bytes.clone(), 8);
        let res =
            parse_manifest_with_limit(&mut short_limit_reader, Some(exact_len - 1), exact_len - 1);
        match res {
            Err(ref err @ ChunkerError::InvalidManifest(_)) => {
                assert_eq!(err.to_string(), expected_limit_error_message());
            }
            other => panic!("expected InvalidManifest when limit < JSON length, got {other:?}"),
        }
        assert_eq!(short_limit_reader.pos, json_bytes.len());
        assert_eq!(
            short_limit_reader.requested_lens,
            vec![json_bytes.len() - 1, 1]
        );
    }

    #[test]
    fn test_parse_manifest_with_limit_preserves_syntax_and_io_errors_before_limit() {
        let bad_syntax = b"{\"version\": \"not_a_number\"}".to_vec();
        let mut syntax_reader = RecordingReader::new(bad_syntax, 8);
        let res = parse_manifest_with_limit(&mut syntax_reader, None, 500);
        assert!(
            matches!(res, Err(ChunkerError::Manifest(_))),
            "expected ChunkerError::Manifest for bad syntax within limit, got {res:?}"
        );

        let manifest = build_sample_manifest("probe_io.bin", 10, 10);
        let json_bytes = serde_json::to_vec_pretty(&manifest).unwrap();
        let exact_len = json_bytes.len() as u64;
        let mut probe_err_reader = RecordingReader::new(json_bytes, 8);
        probe_err_reader.inject_error_at_eof = Some((
            std::io::ErrorKind::PermissionDenied,
            "probe permission denied",
        ));
        let res = parse_manifest_with_limit(&mut probe_err_reader, Some(exact_len), exact_len);
        match res {
            Err(ChunkerError::Io(io_err)) => {
                assert_eq!(io_err.kind(), std::io::ErrorKind::PermissionDenied);
            }
            other => panic!("expected Io(PermissionDenied) from probe, got {other:?}"),
        }
    }

    #[test]
    fn test_predict_manifest_json_size_matches_pretty_writer() {
        let cases: &[(&str, u64, u64)] = &[
            ("empty.dat", 0, 1024),
            ("single_full.bin", 1024, 1024),
            ("nine_bytes.bin", 9, 9),
            ("ten_bytes.bin", 10, 10),
            ("multi_full.bin", 3000, 1000),
            ("multi_short_final.bin", 3007, 1000),
            ("résumé_日本語_v1.bin", 2500, 999),
            ("ten_chunks.bin", 100, 10),
            ("hundred_chunks.bin", 1000, 10),
            ("width_boundary_10005.bin", 1_000_497, 100),
        ];

        for &(name, expected_size, chunk_size) in cases {
            let manifest = build_sample_manifest(name, expected_size, chunk_size);
            let actual_bytes = serde_json::to_vec_pretty(&manifest).unwrap();
            let predicted =
                predict_manifest_json_size_with_limit(name, expected_size, chunk_size, u64::MAX)
                    .expect("prediction should succeed with u64::MAX limit");
            assert_eq!(
                predicted,
                actual_bytes.len() as u64,
                "mismatch for name={name}, expected_size={expected_size}, chunk_size={chunk_size}"
            );
        }
    }

    #[test]
    fn test_predict_manifest_json_size_boundary_and_early_exit() {
        let manifest = build_sample_manifest("boundary.bin", 305, 100);
        let exact = serde_json::to_vec_pretty(&manifest).unwrap().len() as u64;

        let ok_exact = predict_manifest_json_size_with_limit("boundary.bin", 305, 100, exact)
            .expect("exact limit must succeed");
        assert_eq!(ok_exact, exact);

        let err_over = predict_manifest_json_size_with_limit("boundary.bin", 305, 100, exact - 1);
        match err_over {
            Err(ref err @ ChunkerError::InvalidManifest(_)) => {
                assert_eq!(err.to_string(), expected_limit_error_message());
            }
            other => panic!("expected InvalidManifest, got {other:?}"),
        }

        // Large metadata / early exit: u64::MAX bytes at chunk_size = 1 must refuse cleanly without OOM
        let err_huge =
            predict_manifest_json_size_with_limit("huge.bin", u64::MAX, 1, MAX_MANIFEST_BYTES);
        match err_huge {
            Err(ref err @ ChunkerError::InvalidManifest(_)) => {
                assert_eq!(err.to_string(), expected_limit_error_message());
            }
            other => panic!("expected InvalidManifest for huge prediction, got {other:?}"),
        }
    }

    #[test]
    fn test_write_manifest_pretty_with_limit_no_excess_bytes_forwarded() {
        let manifest = build_sample_manifest("write_bound.bin", 250, 100);
        let expected_bytes = serde_json::to_vec_pretty(&manifest).unwrap();
        let exact_len = expected_bytes.len();

        let mut spy_exact = SpyWriter::new(exact_len);
        write_manifest_pretty_with_limit(&mut spy_exact, &manifest, exact_len as u64)
            .expect("exact limit write must succeed");
        assert_eq!(spy_exact.buf, expected_bytes);

        let mut spy_over = SpyWriter::new(exact_len - 1);
        let res =
            write_manifest_pretty_with_limit(&mut spy_over, &manifest, (exact_len - 1) as u64);
        match res {
            Err(ref err @ ChunkerError::InvalidManifest(_)) => {
                assert_eq!(err.to_string(), expected_limit_error_message());
            }
            other => panic!("expected InvalidManifest, got {other:?}"),
        }
        assert!(spy_over.buf.len() < exact_len);
    }

    #[test]
    fn manifest_serialization_and_flush_errors_propagate() {
        struct FailingWriter(bool);
        impl Write for FailingWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                if self.0 {
                    Err(std::io::Error::other("serialize"))
                } else {
                    Ok(buf.len())
                }
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Err(std::io::Error::other("flush"))
            }
        }
        let manifest = build_sample_manifest("file", 8, 4);
        for (write, message) in [(true, "serialize"), (false, "flush")] {
            let err = write_manifest_pretty_with_limit(
                FailingWriter(write),
                &manifest,
                MAX_MANIFEST_BYTES,
            )
            .unwrap_err();
            assert!(
                matches!(&err,ChunkerError::Io(e) if e.kind()==std::io::ErrorKind::Other),
                "{err:?}"
            );
            assert_eq!(err.to_string(), format!("I/O error: {message}"));
        }
    }

    #[test]
    fn test_save_manifest_atomic_with_limit_boundaries_and_occupied_tmp() {
        let dir = tempfile::tempdir().unwrap();
        let bundle_dir = dir.path().join("save_bound.bin.chunks");
        std::fs::create_dir_all(&bundle_dir).unwrap();

        let manifest1 = build_sample_manifest("save_bound.bin", 100, 100);
        let m1_path = save_manifest_atomic_with_limit(&bundle_dir, &manifest1, 4096)
            .expect("initial save must succeed");
        let initial_bytes = read_bytes_from_file(&m1_path);

        let manifest2 = build_sample_manifest("save_bound.bin", 300, 100);
        let m2_bytes = serde_json::to_vec_pretty(&manifest2).unwrap();
        let m2_len = m2_bytes.len() as u64;
        let tmp_path = bundle_dir.join("manifest.json.tmp");

        // 1. Over limit by 1 byte: fails with InvalidManifest, removes owned tmp, preserves manifest1
        let err_over = save_manifest_atomic_with_limit(&bundle_dir, &manifest2, m2_len - 1);
        match err_over {
            Err(ref err @ ChunkerError::InvalidManifest(_)) => {
                assert_eq!(err.to_string(), expected_limit_error_message());
            }
            other => panic!("expected InvalidManifest, got {other:?}"),
        }
        assert!(!tmp_path.exists(), "owned tmp file must be cleaned up");
        assert_eq!(read_bytes_from_file(&m1_path), initial_bytes);

        // 2. Exact at limit: succeeds and replaces manifest.json
        save_manifest_atomic_with_limit(&bundle_dir, &manifest2, m2_len)
            .expect("exact-limit save must succeed");
        assert!(!tmp_path.exists());
        assert_eq!(read_bytes_from_file(&m1_path), m2_bytes);

        // 3. Occupied tmp control with the same valid oversized candidate (`manifest2`) and cap (`m2_len - 1`):
        // Exclusive temp open must refuse with AlreadyExists before serialization reaches the size cap,
        // preserving both the occupied temp and existing manifest2.
        let occupied = b"existing occupied tmp".to_vec();
        std::fs::write(&tmp_path, &occupied).unwrap();
        let err_occupied = save_manifest_atomic_with_limit(&bundle_dir, &manifest2, m2_len - 1);
        match err_occupied {
            Err(ref err @ ChunkerError::Io(ref io_err)) => {
                assert_eq!(io_err.kind(), std::io::ErrorKind::AlreadyExists);
                let expected_occupied_msg = format!(
                    "I/O error: Temporary file already exists: {}. If it is a leftover from an earlier run, remove it and retry.",
                    tmp_path.display()
                );
                assert_eq!(err.to_string(), expected_occupied_msg);
            }
            other => panic!("expected Io(AlreadyExists), got {other:?}"),
        }
        assert_eq!(read_bytes_from_file(&tmp_path), occupied);
        assert_eq!(read_bytes_from_file(&m1_path), m2_bytes);
    }
}
