use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, Metadata};
use std::io::{self, ErrorKind, Read, Seek, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use crate::error::ChunkerError;
use crate::fs_utils::{
    check_free_space, clean_orphan_chunks_with_entries_unstable,
    clean_stale_tmp_files_with_entries_unstable, is_stale_tmp_name, parse_canonical_chunk_index,
};
use crate::guard::TmpFileGuard;
use crate::manifest::{
    ChunkInfo, MAX_MANIFEST_BYTES, Manifest, OriginalFileInfo, canonical_chunk_filename,
    predict_manifest_json_size_with_limit, prepare_manifest_with_limit,
    save_manifest_atomic_with_limit,
};
use crate::progress::{OperationKind, ProgressEvent};
use crate::security::{extract_filename, make_tmp_path, safe_parent, validate_plain_filename};
use crate::stream::{is_cancelled, read_retrying_unstable};
use crate::{BUFFER_SIZE, MIN_CHUNK_SIZE};

mod identity;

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
    let file = open(input_path)?;
    let metadata = inspect(&file)?;
    if !metadata.is_file() {
        return Err(not_regular());
    }

    // Read and identify the same open file, even if the supplied name is an alias.
    split_with_reader_and_limit(
        &mut &file,
        Some(&file),
        &original_filename,
        metadata.len(),
        chunk_size,
        BUFFER_SIZE,
        output_dir,
        cancel_token,
        on_progress,
        MAX_MANIFEST_BYTES,
        clean_fresh_orphans,
        &mut Disk,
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
        None,
        original_filename,
        expected_size,
        chunk_size,
        buffer_size,
        output_dir,
        cancel_token,
        on_progress,
        MAX_MANIFEST_BYTES,
        clean_fresh_orphans,
        &mut Disk,
    )
}

// Keep the filesystem operations that need deterministic failure tests private.
trait SplitIo {
    fn folder_lookup(&mut self, dir: &Path) -> io::Result<Option<Metadata>> {
        lookup(dir)
    }

    fn parent_names(
        &mut self,
        parent: &Path,
    ) -> io::Result<impl Iterator<Item = io::Result<OsString>>> {
        Ok(fs::read_dir(parent)?.map(|entry| entry.map(|e| e.file_name())))
    }

    fn prefix_is_dir(&mut self, path: &Path) -> io::Result<bool> {
        Ok(fs::metadata(path)?.is_dir())
    }

    fn create_tree(&mut self, path: &Path) -> io::Result<()> {
        fs::create_dir_all(path)
    }

    fn create_folder(&mut self, path: &Path) -> io::Result<()> {
        fs::create_dir(path)
    }

    fn bundle_entries(
        &mut self,
        dir: &Path,
    ) -> io::Result<impl Iterator<Item = io::Result<fs::DirEntry>>> {
        fs::read_dir(dir)
    }

    fn ordinary_temp(&mut self, path: &Path) -> io::Result<bool> {
        let meta = fs::symlink_metadata(path)?;
        Ok(meta.is_file() && !linked(&meta))
    }

    fn source_id(&mut self, file: &File) -> io::Result<identity::FileId> {
        identity::source(file)
    }

    fn member_id(&mut self, path: &Path) -> io::Result<identity::FileId> {
        identity::member(path)
    }

    fn create_stage(&mut self, path: &Path) -> io::Result<()> {
        fs::create_dir(path)
    }

    fn inspect(&mut self, file: &File) -> io::Result<Metadata> {
        file.metadata()
    }

    fn open(&mut self, path: &Path) -> io::Result<File> {
        File::open(path)
    }

    fn candidate(&mut self, file: File) -> impl Read {
        file
    }

    fn space(
        &mut self,
        dir: &Path,
        total: u64,
        reused: u64,
        overhead: u64,
    ) -> Result<(), ChunkerError> {
        check_free_space(dir, total, reused, overhead)
    }

    fn writer<'a>(&mut self, file: &'a mut File) -> impl Write + 'a {
        file
    }

    fn sync(&mut self, file: &File) -> io::Result<()> {
        file.sync_all()
    }

    fn prepare(
        &mut self,
        dir: &Path,
        manifest: &Manifest,
        limit: u64,
    ) -> Result<(PathBuf, TmpFileGuard), ChunkerError> {
        prepare_manifest_with_limit(dir, manifest, limit)
    }

    fn remove(&mut self, path: &Path) -> io::Result<()> {
        fs::remove_file(path)
    }

    fn rename(&mut self, from: &Path, to: &Path) -> io::Result<()> {
        fs::rename(from, to)
    }
}

struct Disk;
impl SplitIo for Disk {}

fn lookup(path: &Path) -> io::Result<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn linked(meta: &Metadata) -> bool {
    // A Windows junction is a reparse point but need not be a symbolic link.
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        crate::fs_utils::is_reparse_point(meta.file_attributes())
    }
    #[cfg(not(windows))]
    meta.is_symlink()
}

fn require_member(path: &Path, meta: &Metadata) -> io::Result<()> {
    if !meta.is_file() || linked(meta) {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!(
                "Split bundle member must be a regular file: {}",
                path.display()
            ),
        ));
    }
    Ok(())
}

// Joining a name to a Windows server alone can form a share root. It has
// no filename or parent, so it must not use the current-directory fallback.
fn bundle_folder_parts(dir: &Path) -> io::Result<(&Path, &OsStr)> {
    let name = dir.file_name().ok_or_else(|| {
        io::Error::new(
            ErrorKind::InvalidInput,
            format!(
                "Unsupported Split bundle path (no final folder name): {}",
                dir.display()
            ),
        )
    })?;
    Ok((safe_parent(dir), name))
}

// Lookup established that this directory exists. Only the parent's actual
// names can distinguish an exact match from an alias on this filesystem.
fn require_folder_spelling(dir: &Path, ops: &mut impl SplitIo) -> io::Result<()> {
    let (parent, generated) = bundle_folder_parts(dir)?;
    for name in ops.parent_names(parent)? {
        if name? == generated {
            return Ok(());
        }
    }
    Err(io::Error::new(
        ErrorKind::AlreadyExists,
        format!(
            "A bundle folder already exists with a different spelling: {}. Choose another output folder to keep both backups, or match the existing spelling to resume or replace it.",
            dir.display()
        ),
    ))
}

fn ensure_bundle(dir: &Path, ops: &mut impl SplitIo) -> io::Result<()> {
    let refuse = || {
        io::Error::new(
            ErrorKind::InvalidData,
            format!(
                "Split bundle directory must not be a link: {}",
                dir.display()
            ),
        )
    };
    let mut entry = ops.folder_lookup(dir)?;
    if entry.is_none() {
        let (parent, _) = bundle_folder_parts(dir)?;
        // Recursive creation must not make a child inside an old backup
        // on the way through `missing/..`. Resolve that prefix as supplied.
        if let Some(prefix) = parent
            .ancestors()
            .find(|p| p.components().next_back() == Some(Component::ParentDir))
        {
            if !ops.prefix_is_dir(prefix)? {
                return Err(ErrorKind::NotADirectory.into());
            }
        }
        ops.create_tree(parent)?;
        entry = ops.folder_lookup(dir)?;
    }

    if let Some(meta) = entry {
        if linked(&meta) {
            return Err(refuse());
        }
        if !meta.is_dir() {
            // Preserve the native creation error for a blocking file.
            ops.create_tree(dir)?;
            return Err(ErrorKind::NotADirectory.into());
        }
        require_folder_spelling(dir, ops)?;
    } else {
        // Only exclusive creation proves this run owns the new directory.
        ops.create_folder(dir)?;
    }

    let meta = fs::symlink_metadata(dir)?;
    if linked(&meta) {
        return Err(refuse());
    }
    if !meta.is_dir() {
        return Err(ErrorKind::NotADirectory.into());
    }
    Ok(())
}

struct Members {
    manifest: bool,
    chunks: BTreeMap<usize, u64>,
}

// Listing supplies exact spellings; lookup supplies the directory's own alias
// rules. Two separately listed spellings are distinct even for hard links.
fn inspect_bundle(
    dir: &Path,
    total: usize,
    source: Option<&File>,
    ops: &mut impl SplitIo,
) -> Result<Members, ChunkerError> {
    ensure_bundle(dir, ops)?;
    let mut exact = BTreeSet::new();
    let mut indices = BTreeSet::new();
    let mut temps = Vec::new();
    for entry in ops.bundle_entries(dir)? {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if is_stale_tmp_name(&name) {
            temps.push(entry.path());
        } else if name.eq_ignore_ascii_case("manifest.json") {
            exact.insert(name);
        } else if let Some(index) = parse_canonical_chunk_index(&name.to_ascii_lowercase()) {
            indices.insert(index);
            exact.insert(name);
        }
    }
    let inspect = |name: &str| -> io::Result<Option<u64>> {
        let path = dir.join(name);
        if exact.contains(name) {
            let meta = fs::symlink_metadata(&path)?;
            require_member(&path, &meta)?;
            return Ok(Some(meta.len()));
        }
        if let Some(meta) = lookup(&path)? {
            require_member(&path, &meta)?;
            return Err(io::Error::new(
                ErrorKind::AlreadyExists,
                format!(
                    "Split bundle filename conflicts with an existing entry: {}",
                    path.display()
                ),
            ));
        }
        Ok(None)
    };
    let manifest = inspect("manifest.json")?.is_some();
    let mut chunks = BTreeMap::new();
    for index in (0..total).chain(indices.range(total..).copied()) {
        if let Some(len) = inspect(&canonical_chunk_filename(index))? {
            chunks.insert(index, len);
        }
    }
    let members = Members { manifest, chunks };
    if let Some(file) = source {
        temps = check_source(file, dir, &members, temps, ops)?;
    }
    clean_stale_tmp_files_with_entries_unstable(temps.into_iter().map(Ok), |path| {
        ops.ordinary_temp(path)
    })?;
    Ok(members)
}

// Finish selection before checking identity. Only a temp missing at selection
// can be omitted; a failed identity lookup must never become a cleanup skip.
fn check_source(
    file: &File,
    dir: &Path,
    members: &Members,
    temps: Vec<PathBuf>,
    ops: &mut impl SplitIo,
) -> Result<Vec<PathBuf>, ChunkerError> {
    let mut eligible = Vec::new();
    for path in temps {
        match ops.ordinary_temp(&path) {
            Ok(true) => eligible.push(path),
            Ok(false) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    if !members.manifest && members.chunks.is_empty() && eligible.is_empty() {
        return Ok(eligible);
    }
    let source = ops.source_id(file)?;
    let mut compare = |path: &Path| -> Result<(), ChunkerError> {
        if ops.member_id(path)? == source {
            return Err(ChunkerError::InvalidArgument(
                "Split input is also a file managed by the output bundle. Choose a different output folder.".into(),
            ));
        }
        Ok(())
    };
    if members.manifest {
        compare(&dir.join("manifest.json"))?;
    }
    for &index in members.chunks.keys() {
        compare(&dir.join(canonical_chunk_filename(index)))?;
    }
    for path in &eligible {
        compare(path)?;
    }
    Ok(eligible)
}

fn clean_fresh_orphans(dir: &Path, start: usize) -> Result<(), ChunkerError> {
    let entries = fs::read_dir(dir)?.map(|e| e.map(|entry| entry.path()));
    clean_orphan_chunks_with_entries_unstable(entries, start, |path| {
        require_member(path, &fs::symlink_metadata(path)?)?;
        Ok(true)
    })
}

fn short_source(read: u64, expected: u64) -> ChunkerError {
    io::Error::new(
        ErrorKind::UnexpectedEof,
        format!("File ended prematurely: read {read} bytes, expected {expected}"),
    )
    .into()
}

fn occupied_temp(path: &Path) -> io::Error {
    io::Error::new(
        ErrorKind::AlreadyExists,
        format!(
            "Temporary file already exists: {}. If it is a leftover from an earlier run, remove it and retry.",
            path.display()
        ),
    )
}

#[derive(Default)]
struct Stage(Option<PathBuf>);

impl Stage {
    fn for_write(&mut self, root: &Path, name: &str, ops: &mut impl SplitIo) -> io::Result<&Path> {
        let temp = make_tmp_path(&root.join(name));
        if let Some(meta) = lookup(&temp)? {
            if !meta.is_file() || linked(&meta) {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    format!(
                        "Split temporary path is not a regular file: {}",
                        temp.display()
                    ),
                ));
            }
            return Err(occupied_temp(&temp));
        }
        if self.0.is_none() {
            for attempt in 0..64 {
                let path = root.join(format!(".chunker-stage-{}-{attempt}", std::process::id()));
                match ops.create_stage(&path) {
                    Ok(()) => {
                        self.0 = Some(path);
                        break;
                    }
                    Err(e) if e.kind() == ErrorKind::AlreadyExists && attempt < 63 => continue,
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(self.0.as_deref().expect("stage created or error returned"))
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            // A foreign child must survive, even after successful publication.
            let _ = fs::remove_dir(path);
        }
    }
}

// No cancellation or rollback beyond this boundary. A failed installation
// must not advertise a mixture of chunks under either manifest.
fn install(
    dir: &Path,
    members: &Members,
    reused: usize,
    prepared: &mut [TmpFileGuard],
    (temp, mut manifest_guard): (PathBuf, TmpFileGuard),
    ops: &mut impl SplitIo,
) -> io::Result<()> {
    let manifest_path = dir.join("manifest.json");
    if members.manifest {
        ops.remove(&manifest_path)?;
    }
    for (offset, guard) in prepared.iter_mut().enumerate() {
        let dest = dir.join(canonical_chunk_filename(reused + offset));
        ops.rename(guard.path().expect("prepared chunk is armed"), &dest)?;
        guard.disarm();
    }
    let total = reused + prepared.len();
    for (&index, _) in members.chunks.range(total..) {
        let path = dir.join(canonical_chunk_filename(index));
        require_member(&path, &fs::symlink_metadata(&path)?)?;
        ops.remove(&path)?;
    }
    ops.rename(&temp, &manifest_path)?;
    manifest_guard.disarm();
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn split_with_reader_and_limit<R: Read + Seek, F>(
    reader: &mut R,
    source: Option<&File>,
    original_filename: &str,
    expected_size: u64,
    chunk_size: u64,
    buffer_size: usize,
    output_dir: &Path,
    cancel_token: Option<&Arc<AtomicBool>>,
    mut on_progress: F,
    manifest_limit: u64,
    clean_empty_orphans: impl FnOnce(&Path, usize) -> Result<(), ChunkerError>,
    ops: &mut impl SplitIo,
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

    let predicted = predict_manifest_json_size_with_limit(
        original_filename,
        expected_size,
        chunk_size,
        manifest_limit,
    )?;

    let bundle_dir = output_dir.join(format!("{}.chunks", original_filename));
    let total_chunks = usize::try_from(expected_size.div_ceil(chunk_size))
        .map_err(|_| ChunkerError::InvalidArgument("Total chunks exceeds usize capacity".into()))?;
    let members = inspect_bundle(&bundle_dir, total_chunks, source, ops)?;
    let replacing = members.manifest || !members.chunks.is_empty();

    if expected_size == 0 && !replacing {
        ops.space(&bundle_dir, 0, 0, 1024 * 1024)?;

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

    // ── Resume phase: verify candidate chunks against source bytes ───────────
    let mut resume_chunk_index = 0usize;
    let mut recorded_chunks: Vec<ChunkInfo> = Vec::with_capacity(total_chunks);
    let mut master_hasher = blake3::Hasher::new();
    let mut total_bytes_read = 0u64;

    let mut buffer = vec![0u8; buffer_size];
    let mut candidate_buffer_chunk = if replacing {
        vec![0u8; buffer_size]
    } else {
        Vec::new()
    };

    while replacing && resume_chunk_index < total_chunks {
        if is_cancelled(cancel_token) {
            return Err(ChunkerError::Cancelled);
        }

        let chunk_filename = canonical_chunk_filename(resume_chunk_index);
        let chunk_path = bundle_dir.join(&chunk_filename);

        let expected_this_chunk = chunk_size.min(expected_size - total_bytes_read);
        if members.chunks.get(&resume_chunk_index) != Some(&expected_this_chunk) {
            break;
        }

        // Checkpoint master hasher and reader position only after size check passes
        let checkpoint_hasher = master_hasher.clone();
        let checkpoint_pos = reader.stream_position()?;

        let file = ops.open(&chunk_path)?;
        let opened = ops.inspect(&file)?;
        require_member(&chunk_path, &opened)?;
        if opened.len() != expected_this_chunk {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                format!(
                    "Chunk size changed before comparison: {}",
                    chunk_path.display()
                ),
            )
            .into());
        }
        let mut chunk_file = ops.candidate(file);
        let mut chunk_hasher = blake3::Hasher::new();
        let mut chunk_bytes_verified = 0u64;
        let mut mismatch = false;

        while chunk_bytes_verified < expected_this_chunk {
            let to_read =
                (expected_this_chunk - chunk_bytes_verified).min(buffer_size as u64) as usize;

            let source_n = read_full(reader, &mut buffer[..to_read])?;
            if source_n != to_read {
                return Err(short_source(
                    total_bytes_read + chunk_bytes_verified + source_n as u64,
                    expected_size,
                ));
            }
            let chunk_n = read_full(&mut chunk_file, &mut candidate_buffer_chunk[..to_read])?;
            if chunk_n != to_read {
                return Err(io::Error::new(
                    ErrorKind::UnexpectedEof,
                    format!("Chunk ended prematurely: {}", chunk_path.display()),
                )
                .into());
            }
            if is_cancelled(cancel_token) {
                return Err(ChunkerError::Cancelled);
            }

            if buffer[..to_read] != candidate_buffer_chunk[..to_read] {
                mismatch = true;
                break;
            }

            master_hasher.update(&buffer[..source_n]);
            chunk_hasher.update(&candidate_buffer_chunk[..chunk_n]);
            chunk_bytes_verified += source_n as u64;
        }

        drop(chunk_file);

        if mismatch {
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

    drop(candidate_buffer_chunk);
    // The last reuse callback can cancel even when there is nothing to write.
    if is_cancelled(cancel_token) {
        return Err(ChunkerError::Cancelled);
    }

    let overhead = if replacing {
        predicted.saturating_add(1_048_576)
    } else {
        1_048_576
    };
    ops.space(&bundle_dir, expected_size, total_bytes_read, overhead)?;

    // ── Write phase: write remaining chunks ──────────────────────────────────
    let mut current_chunk_index = resume_chunk_index;
    let mut current_chunk_written = 0u64;
    let mut chunk_hasher = blake3::Hasher::new();

    // Reverse drop order: close the writer, remove owned files, then the empty stage.
    let mut stage = Stage::default();
    let mut prepared = Vec::new();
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
                let dir = if replacing {
                    stage.for_write(&bundle_dir, &chunk_filename, ops)?
                } else {
                    &bundle_dir
                };
                let tmp_chunk_path = make_tmp_path(&dir.join(&chunk_filename));

                let file = match std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&tmp_chunk_path)
                {
                    Ok(file) => {
                        chunk_guard.reset(tmp_chunk_path);
                        file
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                        return Err(occupied_temp(&tmp_chunk_path).into());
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
            ops.writer(chunk_writer.as_mut().unwrap())
                .write_all(slice)?;
            chunk_hasher.update(slice);

            current_chunk_written += slice_len as u64;
            buffer_offset += slice_len;

            if current_chunk_written == expected_this_chunk {
                let file = chunk_writer.take().unwrap();
                ops.sync(&file)?;
                drop(file);

                let chunk_hash = chunk_hasher.finalize().to_hex().to_string();
                let chunk_filename = canonical_chunk_filename(current_chunk_index);
                if replacing {
                    prepared.push(std::mem::replace(&mut chunk_guard, TmpFileGuard::empty()));
                } else {
                    fs::rename(
                        chunk_guard.path().expect("active chunk is armed"),
                        bundle_dir.join(&chunk_filename),
                    )?;
                    chunk_guard.disarm();
                }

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
        return Err(short_source(total_bytes_read, expected_size));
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

    if !replacing {
        clean_fresh_orphans(&bundle_dir, total_chunks)?;
    }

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

    if replacing {
        let dir = stage.for_write(&bundle_dir, "manifest.json", ops)?;
        let staged_manifest = ops.prepare(dir, &manifest, manifest_limit)?;
        if is_cancelled(cancel_token) {
            return Err(ChunkerError::Cancelled);
        }
        install(
            &bundle_dir,
            &members,
            resume_chunk_index,
            &mut prepared,
            staged_manifest,
            ops,
        )?;
    } else {
        if is_cancelled(cancel_token) {
            return Err(ChunkerError::Cancelled);
        }
        save_manifest_atomic_with_limit(&bundle_dir, &manifest, manifest_limit)?;
    }

    Ok(SplitSummary {
        bundle_path: bundle_dir,
        reused_chunks: resume_chunk_index,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs_utils::clean_orphan_chunks;
    use crate::manifest::parse_manifest_with_limit;
    use crate::merge::merge_bundle;
    use crate::verify::verify_bundle;
    use std::cell::Cell;
    use std::collections::BTreeMap;
    use std::io::Cursor;
    use std::io::{ErrorKind, SeekFrom};
    use std::rc::Rc;
    use std::sync::atomic::Ordering;

    fn bytes(path: &Path) -> Vec<u8> {
        let mut data = Vec::new();
        File::open(path).unwrap().read_to_end(&mut data).unwrap();
        data
    }

    type Files = BTreeMap<String, Vec<u8>>;
    fn files(dir: &Path) -> Files {
        fs::read_dir(dir)
            .unwrap()
            .map(|item| {
                let entry = item.unwrap();
                assert!(
                    entry.file_type().unwrap().is_file(),
                    "unexpected entry {:?}",
                    entry.path()
                );
                (
                    entry.file_name().into_string().unwrap(),
                    bytes(&entry.path()),
                )
            })
            .collect()
    }

    fn assert_io(err: ChunkerError, kind: ErrorKind, text: &str) {
        assert!(
            matches!(&err,ChunkerError::Io(e) if e.kind()==kind),
            "{err:?}"
        );
        assert_eq!(err.to_string(), format!("I/O error: {text}"));
    }

    fn cancelled(err: ChunkerError) {
        assert!(matches!(err, ChunkerError::Cancelled), "{err:?}");
        assert_eq!(err.to_string(), "Operation cancelled by user");
    }

    mod source_protection {
        use super::*;

        const MESSAGE: &str = "Split input is also a file managed by the output bundle. Choose a different output folder.";

        const FIRST: &str = "part-0009.chk.tmp";
        const SECOND: &str = "part-0008.chk.tmp";
        const LAST: &str = "manifest.json.tmp";

        #[derive(Default)]
        struct Probe {
            calls: Vec<String>,
            fail: &'static str,
            error: Option<io::Error>,
            cancel: Option<Arc<AtomicBool>>,
        }

        impl Probe {
            fn record(&mut self, phase: &str, path: &Path) -> io::Result<()> {
                let name = path.file_name().unwrap().to_str().unwrap();
                assert!(self.calls.len() < 20, "unexpected repeated inspection");
                let event = format!("{phase}:{name}");
                let fail = event == self.fail;
                self.calls.push(event);
                if let Some(token) = &self.cancel {
                    token.store(true, Ordering::Relaxed);
                }
                if fail {
                    return Err(self.error.take().unwrap());
                }
                Ok(())
            }
        }

        impl SplitIo for Probe {
            fn bundle_entries(
                &mut self,
                dir: &Path,
            ) -> io::Result<impl Iterator<Item = io::Result<fs::DirEntry>>> {
                let mut entries = fs::read_dir(dir)?.collect::<io::Result<Vec<_>>>()?;
                entries.sort_by_key(|e| std::cmp::Reverse(e.file_name()));
                Ok(entries.into_iter().map(Ok))
            }

            fn ordinary_temp(&mut self, path: &Path) -> io::Result<bool> {
                let phase = if self.calls.iter().any(|c| c == "id:source") {
                    "recheck"
                } else {
                    "select"
                };
                self.record(phase, path)?;
                Disk.ordinary_temp(path)
            }

            fn source_id(&mut self, file: &File) -> io::Result<identity::FileId> {
                self.record("id", Path::new("source"))?;
                identity::source(file)
            }

            fn member_id(&mut self, path: &Path) -> io::Result<identity::FileId> {
                self.record("id", path)?;
                identity::member(path)
            }

            fn open(&mut self, _: &Path) -> io::Result<File> {
                panic!("candidate opened")
            }
            fn space(&mut self, _: &Path, _: u64, _: u64, _: u64) -> Result<(), ChunkerError> {
                panic!("space checked")
            }
            fn create_stage(&mut self, _: &Path) -> io::Result<()> {
                panic!("stage created")
            }
            fn remove(&mut self, _: &Path) -> io::Result<()> {
                panic!("member removed")
            }
            fn rename(&mut self, _: &Path, _: &Path) -> io::Result<()> {
                panic!("member renamed")
            }
        }

        fn refusal(fail: &'static str, kind: Option<ErrorKind>, expected: &[&str]) {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join("source.chunks");
            fs::create_dir(&dir).unwrap();
            for name in [
                "manifest.json",
                "part-0000.chk",
                "part-10000.chk",
                FIRST,
                SECOND,
                LAST,
            ] {
                fs::write(dir.join(name), b"data").unwrap();
            }
            let source = File::open(dir.join(SECOND)).unwrap();
            let before = files(&dir);
            let token = Arc::new(AtomicBool::new(false));
            let make_error = |k| {
                if k == ErrorKind::NotFound {
                    File::open(tmp.path().join("missing")).unwrap_err()
                } else {
                    io::Error::new(k, "injected lookup")
                }
            };
            let mut probe = Probe {
                fail,
                error: kind.map(make_error),
                cancel: Some(token.clone()),
                ..Probe::default()
            };
            let error = split_with_reader_and_limit(
                &mut ZeroIoPanicReader,
                Some(&source),
                "source",
                4,
                4,
                2,
                tmp.path(),
                Some(&token),
                |_| panic!("progress"),
                MAX_MANIFEST_BYTES,
                |_, _| panic!("orphan cleanup"),
                &mut probe,
            )
            .unwrap_err();
            assert_eq!(files(&dir), before);
            assert_eq!(probe.calls, expected);
            assert!(token.load(Ordering::Relaxed));
            if let Some(k) = kind {
                let cause = make_error(k);
                assert_eq!(error.to_string(), format!("I/O error: {cause}"));
                assert!(
                    matches!(error,ChunkerError::Io(e) if e.kind()==k && e.raw_os_error()==cause.raw_os_error())
                );
            } else {
                assert_eq!(error.to_string(), format!("Invalid argument: {MESSAGE}"));
                assert!(matches!(error,ChunkerError::InvalidArgument(s) if s==MESSAGE));
            }
        }

        const ORDER: &[&str] = &[
            "select:part-0009.chk.tmp",
            "select:part-0008.chk.tmp",
            "select:manifest.json.tmp",
            "id:source",
            "id:manifest.json",
            "id:part-0000.chk",
            "id:part-10000.chk",
            "id:part-0009.chk.tmp",
            "id:part-0008.chk.tmp",
        ];

        #[test]
        fn late_conflict_precedes_cleanup_and_cancellation() {
            refusal("", None, ORDER);
        }

        #[test]
        fn missing_selected_temp_stops_before_cleanup() {
            refusal("id:part-0008.chk.tmp", Some(ErrorKind::NotFound), ORDER);
        }

        #[test]
        fn inspection_source_and_member_errors_stop_immediately() {
            for stop in [2, 4, 5, 6, 7, 9] {
                refusal(
                    ORDER[stop - 1],
                    Some(ErrorKind::PermissionDenied),
                    &ORDER[..stop],
                );
            }
        }

        #[test]
        fn initial_absence_omits_temp_and_cleanup_absence_skips_it() {
            for (fail, expected) in [
                (
                    "select:part-0009.chk.tmp",
                    vec![
                        "select:part-0009.chk.tmp",
                        "select:part-0008.chk.tmp",
                        "id:source",
                        "id:part-0008.chk.tmp",
                        "recheck:part-0008.chk.tmp",
                    ],
                ),
                (
                    "recheck:part-0009.chk.tmp",
                    vec![
                        "select:part-0009.chk.tmp",
                        "select:part-0008.chk.tmp",
                        "id:source",
                        "id:part-0009.chk.tmp",
                        "id:part-0008.chk.tmp",
                        "recheck:part-0009.chk.tmp",
                        "recheck:part-0008.chk.tmp",
                    ],
                ),
            ] {
                let tmp = tempfile::tempdir().unwrap();
                let dir = tmp.path();
                fs::write(dir.join(FIRST), b"keep").unwrap();
                fs::write(dir.join(SECOND), b"remove").unwrap();
                let source = File::create_new(dir.join("input")).unwrap();
                let mut probe = Probe {
                    fail,
                    error: Some(ErrorKind::NotFound.into()),
                    ..Probe::default()
                };
                inspect_bundle(dir, 0, Some(&source), &mut probe).unwrap();
                assert_eq!(probe.calls, expected);
                assert_eq!(bytes(&dir.join(FIRST)), b"keep");
                assert!(!dir.join(SECOND).try_exists().unwrap());
            }
        }

        #[test]
        fn empty_selection_needs_no_identity() {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            fs::create_dir(dir.join(FIRST)).unwrap();
            let source = File::create_new(dir.join("part-9.chk.tmp")).unwrap();
            let mut probe = Probe::default();
            inspect_bundle(dir, 0, Some(&source), &mut probe).unwrap();
            assert_eq!(probe.calls, ["select:part-0009.chk.tmp"]);
            assert!(dir.join(FIRST).is_dir());
        }

        #[test]
        fn opened_file_controls_both_directions() {
            for opened_inside in [true, false] {
                let temp = tempfile::tempdir().unwrap();
                let root = temp.path();
                let dir = root.join(if opened_inside {
                    "data.bin.chunks"
                } else {
                    "manifest.json.tmp.chunks"
                });
                fs::create_dir(&dir).unwrap();
                let inside = dir.join("manifest.json.tmp");
                let outside = root.join("data.bin");
                fs::write(&inside, b"old").unwrap();
                fs::write(&outside, b"new").unwrap();
                let (given, opened) = if opened_inside {
                    (&outside, &inside)
                } else {
                    (&inside, &outside)
                };
                let mut opens = 0;
                let mut events = 0;
                let result = split_file_with_io(
                    given,
                    root,
                    MIN_CHUNK_SIZE,
                    None,
                    |_| events += 1,
                    |path| {
                        assert_eq!(path, given);
                        opens += 1;
                        File::open(opened)
                    },
                    File::metadata,
                );
                assert_eq!(opens, 1);
                if opened_inside {
                    assert_eq!(events, 0);
                    let error = result.unwrap_err();
                    assert_eq!(error.to_string(), format!("Invalid argument: {MESSAGE}"));
                    assert!(matches!(error,ChunkerError::InvalidArgument(s) if s==MESSAGE));
                    assert_eq!(bytes(&inside), b"old");
                } else {
                    assert_eq!(result.unwrap().bundle_path, dir);
                    assert_eq!(events, 1);
                    verify_bundle(&dir, None, |_| {}).unwrap();
                    let dest = root.join("restored.bin");
                    merge_bundle(&dir, Some(&dest), false, None, |_| {}).unwrap();
                    assert_eq!(bytes(&dest), b"new");
                }
                assert_eq!(bytes(&outside), b"new");
            }
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum Fault {
        None,
        Position,
        Rewind,
        Open,
        Inspect,
        Directory,
        Length,
        SourceEof,
        ChunkEof,
        ChunkRead,
        ShortReads,
        ProbeCancel,
        ProbeError,
        Stage,
        OccupiedChunk,
        OccupiedManifest,
        Foreign,
        Write,
        Sync,
        ShortWrite,
        Limit,
        Prepare,
        ManifestSync,
        BeforeSwitch,
        RemoveManifest,
        SecondRename,
        Surplus,
        Publish,
    }

    struct Source<'a> {
        data: Cursor<&'a [u8]>,
        fault: Fault,
        token: Arc<AtomicBool>,
        reads: Rc<Cell<usize>>,
        positions: usize,
        rewinds: usize,
    }
    impl Read for Source<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = self.reads.get() + 1;
            assert!(n <= 32, "source read limit exceeded");
            self.reads.set(n);
            match self.fault {
                Fault::ProbeCancel => {
                    assert_eq!(buf.len(), 1);
                    self.token.store(true, Ordering::Relaxed);
                }
                Fault::ProbeError if self.data.position() == self.data.get_ref().len() as u64 => {
                    assert_eq!(buf.len(), 1);
                    return Err(io::Error::other("probe"));
                }
                Fault::ShortReads if n == 1 => return Err(ErrorKind::Interrupted.into()),
                Fault::ShortReads => return self.data.read(&mut buf[..1]),
                Fault::SourceEof if self.data.position() == self.data.get_ref().len() as u64 => {
                    self.token.store(true, Ordering::Relaxed)
                }
                _ => {}
            }
            self.data.read(buf)
        }
    }
    impl Seek for Source<'_> {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            match pos {
                SeekFrom::Current(0) => {
                    self.positions += 1;
                    assert!(self.positions <= 4, "too many position checks");
                    if self.fault == Fault::Position {
                        return Err(io::Error::other("position"));
                    }
                }
                SeekFrom::Start(_) => {
                    self.rewinds += 1;
                    assert_eq!(self.rewinds, 1, "second rewind");
                    if self.fault == Fault::Rewind {
                        return Err(io::Error::other("rewind"));
                    }
                }
                _ => panic!("unexpected seek"),
            }
            self.data.seek(pos)
        }
    }

    struct Candidate {
        file: File,
        fault: Fault,
        token: Arc<AtomicBool>,
        calls: Rc<Cell<usize>>,
    }
    impl Read for Candidate {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = self.calls.get() + 1;
            assert!(n <= 24, "candidate read limit exceeded");
            self.calls.set(n);
            match self.fault {
                Fault::ChunkRead => Err(io::Error::other("candidate")),
                Fault::ChunkEof if n == 1 => self.file.read(&mut buf[..1]),
                Fault::ChunkEof => {
                    self.token.store(true, Ordering::Relaxed);
                    Ok(0)
                }
                Fault::ShortReads if n == 1 => Err(ErrorKind::Interrupted.into()),
                Fault::ShortReads => self.file.read(&mut buf[..1]),
                _ => self.file.read(buf),
            }
        }
    }

    struct Writer<'a>(&'a mut File, Fault, Rc<Cell<usize>>);
    impl Write for Writer<'_> {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            let n = self.2.get() + 1;
            assert!(n <= 16, "writer call limit exceeded");
            self.2.set(n);
            match self.1 {
                Fault::ShortWrite => self.0.write(&data[..1]),
                Fault::Write if n == 3 => Err(io::Error::other("write")),
                _ => self.0.write(data),
            }
        }
        fn flush(&mut self) -> io::Result<()> {
            self.0.flush()
        }
    }

    struct Run {
        root: tempfile::TempDir,
        dir: PathBuf,
        original: Files,
        fault: Fault,
        token: Arc<AtomicBool>,
        reads: Rc<Cell<usize>>,
        candidates: Rc<Cell<usize>>,
        writes: Rc<Cell<usize>>,
        opens: usize,
        inspections: usize,
        available: u64,
        spaces: usize,
        attempts: Vec<(PathBuf, usize)>,
        syncs: usize,
        preparations: usize,
        install: Vec<String>,
        reads_at_switch: Option<usize>,
        late_cancel: bool,
    }
    impl Run {
        fn new(fault: Fault) -> Self {
            let root = tempfile::tempdir().unwrap();
            let dir = split_with_reader_unstable(
                &mut Cursor::new(b"abcdefgh"),
                "file",
                8,
                4,
                2,
                root.path(),
                None,
                |_| {},
            )
            .unwrap()
            .bundle_path;
            verify_bundle(&dir, None, |_| {}).unwrap();
            let original = files(&dir);
            Self {
                root,
                dir,
                original,
                fault,
                token: Arc::new(AtomicBool::new(false)),
                reads: Rc::default(),
                candidates: Rc::default(),
                writes: Rc::default(),
                opens: 0,
                inspections: 0,
                available: u64::MAX,
                spaces: 0,
                attempts: vec![],
                syncs: 0,
                preparations: 0,
                install: vec![],
                reads_at_switch: None,
                late_cancel: false,
            }
        }
        fn source<'a>(&self, data: &'a [u8]) -> Source<'a> {
            Source {
                data: Cursor::new(data),
                fault: self.fault,
                token: self.token.clone(),
                reads: self.reads.clone(),
                positions: 0,
                rewinds: 0,
            }
        }
        fn split(
            &mut self,
            reader: &mut Source<'_>,
            size: u64,
            progress: impl FnMut(ProgressEvent),
        ) -> Result<SplitSummary, ChunkerError> {
            let root = self.root.path().to_owned();
            let token = self.token.clone();
            split_with_reader_and_limit(
                reader,
                None,
                "file",
                size,
                4,
                2,
                &root,
                Some(&token),
                progress,
                MAX_MANIFEST_BYTES,
                clean_orphan_chunks,
                self,
            )
        }
        fn intact(&self) {
            assert_eq!(files(&self.dir), self.original);
            verify_bundle(&self.dir, None, |_| {}).unwrap();
        }
        fn stage(&self, n: usize) -> PathBuf {
            self.dir
                .join(format!(".chunker-stage-{}-{n}", std::process::id()))
        }
        fn installing(&mut self, path: &Path, fail: Fault) -> io::Result<()> {
            self.reads_at_switch.get_or_insert(self.reads.get());
            self.install
                .push(path.file_name().unwrap().to_str().unwrap().to_owned());
            if self.late_cancel {
                self.token.store(true, Ordering::Relaxed);
            }
            if self.fault == fail {
                return Err(io::Error::other("installation"));
            }
            Ok(())
        }
    }
    impl SplitIo for Run {
        fn open(&mut self, path: &Path) -> io::Result<File> {
            self.opens += 1;
            assert!(self.opens <= 3, "unexpected candidate open");
            if self.fault == Fault::Open {
                return Err(io::Error::other("open"));
            }
            File::open(path)
        }
        fn inspect(&mut self, file: &File) -> io::Result<Metadata> {
            self.inspections += 1;
            match self.fault {
                Fault::Inspect => Err(io::Error::other("inspect")),
                Fault::Directory => self.dir.metadata(),
                Fault::Length => self.dir.join("manifest.json").metadata(),
                _ => file.metadata(),
            }
        }
        fn candidate(&mut self, file: File) -> impl Read {
            Candidate {
                file,
                fault: self.fault,
                token: self.token.clone(),
                calls: self.candidates.clone(),
            }
        }
        fn space(
            &mut self,
            dir: &Path,
            total: u64,
            reused: u64,
            overhead: u64,
        ) -> Result<(), ChunkerError> {
            self.spaces += 1;
            assert_eq!(dir, self.dir);
            crate::fs_utils::check_free_space_with(dir, total, reused, overhead, |_| {
                Ok(self.available)
            })
        }
        fn create_stage(&mut self, path: &Path) -> io::Result<()> {
            self.attempts.push((path.to_owned(), self.reads.get()));
            assert!(self.attempts.len() <= 65, "stage attempt limit exceeded");
            if self.fault == Fault::Stage {
                return Err(io::Error::other("stage"));
            }
            fs::create_dir(path)?;
            let child = match self.fault {
                Fault::OccupiedChunk => "part-0001.chk.tmp",
                Fault::OccupiedManifest => "manifest.json.tmp",
                Fault::Foreign => "keep",
                _ => return Ok(()),
            };
            fs::write(path.join(child), b"foreign")
        }
        fn writer<'a>(&mut self, file: &'a mut File) -> impl Write + 'a {
            Writer(file, self.fault, self.writes.clone())
        }
        fn sync(&mut self, file: &File) -> io::Result<()> {
            self.syncs += 1;
            if self.fault == Fault::Sync && self.syncs == 2 {
                return Err(io::Error::other("sync"));
            }
            file.sync_all()
        }
        fn prepare(
            &mut self,
            dir: &Path,
            manifest: &Manifest,
            limit: u64,
        ) -> Result<(PathBuf, TmpFileGuard), ChunkerError> {
            self.preparations += 1;
            if self.fault == Fault::Prepare {
                return Err(io::Error::other("prepare").into());
            }
            if self.fault == Fault::ManifestSync {
                return crate::manifest::prepare_manifest_with_sync(dir, manifest, limit, |file| {
                    assert_eq!(
                        file.metadata()?.len(),
                        serde_json::to_vec_pretty(manifest).unwrap().len() as u64
                    );
                    Err(io::Error::other("manifest sync"))
                });
            }
            let limit = if self.fault == Fault::Limit { 1 } else { limit };
            let result = prepare_manifest_with_limit(dir, manifest, limit)?;
            assert_eq!(
                bytes(&result.0),
                serde_json::to_vec_pretty(manifest).unwrap()
            );
            if self.fault == Fault::BeforeSwitch {
                for (name, expected) in &self.original {
                    assert_eq!(bytes(&self.dir.join(name)), *expected);
                }
                self.token.store(true, Ordering::Relaxed);
            }
            Ok(result)
        }
        fn remove(&mut self, path: &Path) -> io::Result<()> {
            self.installing(
                path,
                if path.ends_with("manifest.json") {
                    Fault::RemoveManifest
                } else {
                    Fault::Surplus
                },
            )?;
            fs::remove_file(path)
        }
        fn rename(&mut self, from: &Path, to: &Path) -> io::Result<()> {
            if to.ends_with("part-0000.chk") {
                self.install.push("part-0000.chk".into());
            } else {
                self.installing(
                    to,
                    if to.ends_with("manifest.json") {
                        Fault::Publish
                    } else {
                        Fault::SecondRename
                    },
                )?;
            }
            fs::rename(from, to)
        }
    }

    #[test]
    fn short_first_pair_never_reads_candidate() {
        let mut run = Run::new(Fault::SourceEof);
        let mut reader = run.source(b"a");
        let err = run
            .split(&mut reader, 8, |_| panic!("unexpected progress"))
            .unwrap_err();
        assert_io(
            err,
            ErrorKind::UnexpectedEof,
            "File ended prematurely: read 1 bytes, expected 8",
        );
        assert_eq!(
            (
                run.reads.get(),
                run.opens,
                run.candidates.get(),
                reader.rewinds
            ),
            (2, 1, 0, 0)
        );
        assert!(run.token.load(Ordering::Relaxed));
        run.intact();
    }

    #[test]
    fn failed_probe_without_writes_never_stages() {
        for (data, reads, progress) in [(&b""[..], 1, vec![]), (b"abcdefgh", 5, vec![4, 8])] {
            let mut run = Run::new(Fault::ProbeError);
            let mut reader = run.source(data);
            let mut events = vec![];
            let err = run
                .split(&mut reader, data.len() as u64, |e| {
                    events.push(e.bytes_processed)
                })
                .unwrap_err();
            assert_io(err, ErrorKind::Other, "probe");
            assert_eq!(events, progress);
            assert_eq!(
                (run.reads.get(), run.spaces, run.preparations),
                (reads, 1, 0)
            );
            assert!(run.attempts.is_empty());
            run.intact();
        }
    }

    #[test]
    fn root_occupant_precedes_first_stage_attempt() {
        for (name, data, progress, reads) in [
            ("manifest.json.tmp", &b"abcdefgh"[..], vec![4, 8], 5),
            ("part-0001.chk.tmp", b"abcd1234", vec![4], 4),
        ] {
            let mut run = Run::new(Fault::Stage);
            let mut reader = run.source(data);
            let mut events = vec![];
            let path = run.dir.join(name);
            let err = run
                .split(&mut reader, 8, |e| {
                    events.push(e.bytes_processed);
                    if e.bytes_processed == 4 {
                        fs::write(&path, b"foreign").unwrap();
                    }
                })
                .unwrap_err();
            assert_io(
                err,
                ErrorKind::AlreadyExists,
                &format!(
                    "Temporary file already exists: {}. If it is a leftover from an earlier run, remove it and retry.",
                    path.display()
                ),
            );
            assert_eq!(events, progress);
            assert_eq!((run.reads.get(), run.preparations), (reads, 0));
            assert!(run.attempts.is_empty());
            run.original.insert(name.into(), b"foreign".to_vec());
            run.intact();
        }
    }

    #[test]
    fn install_checks_surplus_type_before_removal() {
        // Supply an inventory directly, without a live filesystem swap.
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("part-10000.chk");
        fs::create_dir(&path).unwrap();
        let members = Members {
            manifest: false,
            chunks: BTreeMap::from([(10000, 4)]),
        };
        let tmp = root.path().join("prepared");
        fs::write(&tmp, b"prepared").unwrap();
        let err = install(
            root.path(),
            &members,
            0,
            &mut [],
            (tmp.clone(), TmpFileGuard::new(tmp)),
            &mut Disk,
        )
        .unwrap_err();
        assert_io(
            err.into(),
            ErrorKind::InvalidData,
            &format!(
                "Split bundle member must be a regular file: {}",
                path.display()
            ),
        );
        assert!(path.symlink_metadata().unwrap().is_dir());
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
    }

    #[test]
    fn comparison_stops_on_short_source_before_candidate_and_cancellation() {
        let mut run = Run::new(Fault::SourceEof);
        let mut reader = run.source(b"abcdefg");
        let mut events = vec![];
        let err = run
            .split(&mut reader, 8, |e| events.push(e.bytes_processed))
            .unwrap_err();
        assert_io(
            err,
            ErrorKind::UnexpectedEof,
            "File ended prematurely: read 7 bytes, expected 8",
        );
        assert_eq!(events, [4]);
        assert_eq!(
            (run.reads.get(), run.candidates.get(), reader.rewinds),
            (5, 3, 0)
        );
        assert!(run.token.load(Ordering::Relaxed));
        assert_eq!(run.spaces, 0);
        assert!(run.attempts.is_empty());
        run.intact();
    }

    #[test]
    fn comparison_stops_on_short_candidate_before_cancellation() {
        let mut run = Run::new(Fault::ChunkEof);
        let mut reader = run.source(b"abcdefgh");
        let err = run
            .split(&mut reader, 8, |_| panic!("unexpected progress"))
            .unwrap_err();
        assert_io(
            err,
            ErrorKind::UnexpectedEof,
            &format!(
                "Chunk ended prematurely: {}",
                run.dir.join("part-0000.chk").display()
            ),
        );
        assert_eq!(
            (run.reads.get(), run.candidates.get(), reader.rewinds),
            (1, 2, 0)
        );
        assert!(run.token.load(Ordering::Relaxed));
        assert_eq!(run.spaces, 0);
        assert!(run.attempts.is_empty());
        run.intact();
    }

    #[test]
    fn comparison_errors_stop_before_space() {
        use Fault::*;
        for (fault, text, opens, inspections, reads, rewinds) in [
            (Position, "position", 0, 0, 0, 0),
            (Open, "open", 1, 0, 0, 0),
            (Inspect, "inspect", 1, 1, 0, 0),
            (
                Directory,
                "Split bundle member must be a regular file",
                1,
                1,
                0,
                0,
            ),
            (Length, "Chunk size changed before comparison", 1, 1, 0, 0),
            (ChunkRead, "candidate", 1, 1, 1, 0),
            (Rewind, "rewind", 1, 1, 1, 1),
        ] {
            let mut run = Run::new(fault);
            let mut reader = run.source(b"12345678");
            let err = run
                .split(&mut reader, 8, |_| panic!("unexpected progress"))
                .unwrap_err();
            if matches!(fault, Length | Directory) {
                assert_io(
                    err,
                    ErrorKind::InvalidData,
                    &format!("{text}: {}", run.dir.join("part-0000.chk").display()),
                );
            } else {
                assert_io(err, ErrorKind::Other, text);
            }
            assert_eq!(
                (reader.positions, reader.rewinds, run.opens, run.inspections),
                (1, rewinds, opens, inspections)
            );
            assert_eq!(
                (run.reads.get(), run.candidates.get(), run.spaces),
                (reads, reads, 0)
            );
            assert!(run.attempts.is_empty());
            run.intact();
        }
    }

    #[test]
    fn interrupted_short_pairs_and_last_reuse_cancel() {
        let mut run = Run::new(Fault::ShortReads);
        let mut reader = run.source(b"abcdefgh");
        let token = run.token.clone();
        let mut events = vec![];
        let err = run
            .split(&mut reader, 8, |e| {
                events.push(e.bytes_processed);
                if e.bytes_processed == 8 {
                    token.store(true, Ordering::Relaxed);
                }
            })
            .unwrap_err();
        cancelled(err);
        assert_eq!(events, [4, 8]);
        assert_eq!(
            (run.reads.get(), run.candidates.get(), reader.rewinds),
            (9, 9, 0)
        );
        assert_eq!(run.spaces, 0);
        assert!(run.attempts.is_empty());
        run.intact();
    }

    #[test]
    fn replacement_space_boundary() {
        for (data, total, remaining, reads) in [
            (&b""[..], 0, 0, 0),
            (b"abcdefgh", 8, 0, 4),
            (b"abcd1234", 8, 4, 3),
            (b"12345678", 8, 8, 1),
            (b"", 32000, 32000, 0),
        ] {
            for short in [true, false] {
                let mut run = Run::new(Fault::None);
                let mut reader = run.source(data);
                let mut manifest = crate::load_manifest(&run.dir).unwrap();
                manifest.original_file.size_bytes = total;
                manifest.total_chunks = (total / 4) as usize;
                manifest.chunks = (0..manifest.total_chunks)
                    .map(|index| ChunkInfo {
                        index,
                        file_name: format!("part-{index:04}.chk"),
                        size_bytes: 4,
                        blake3: "0".repeat(64),
                    })
                    .collect();
                let len = serde_json::to_vec_pretty(&manifest).unwrap().len() as u64;
                if total == 32000 {
                    assert!(len > 1_048_576);
                    // Absent chunk zero ends comparison without reading.
                    fs::remove_file(run.dir.join("part-0000.chk")).unwrap();
                    run.original.remove("part-0000.chk");
                }
                let required = remaining + len + 1_048_576;
                let available = required - u64::from(short);
                run.available = available;
                let result = run.split(&mut reader, total, |_| {});
                assert_eq!(run.spaces, 1);
                if short {
                    let err = result.unwrap_err();
                    assert!(
                        matches!(&err,ChunkerError::InsufficientSpace{required:r,available:a,target} if *r==required && *a==available && *target==run.dir)
                    );
                    assert_eq!(
                        err.to_string(),
                        format!(
                            "Insufficient disk space on {}: required {required} bytes, available {available} bytes",
                            run.dir.display()
                        )
                    );
                    assert_eq!(run.reads.get(), reads);
                } else if total == 32000 {
                    assert_io(
                        result.unwrap_err(),
                        ErrorKind::UnexpectedEof,
                        "File ended prematurely: read 0 bytes, expected 32000",
                    );
                    assert_eq!(run.reads.get(), 1);
                } else {
                    result.unwrap();
                    verify_bundle(&run.dir, None, |_| {}).unwrap();
                    continue;
                }
                assert!(run.attempts.is_empty());
                assert_eq!(files(&run.dir), run.original);
                if total != 32000 {
                    run.intact();
                }
            }
        }
    }

    #[test]
    fn stage_is_lazy_and_exclusive() {
        for (data, first, reads) in [
            (&b""[..], 1, 1),
            (b"abcdefgh", 5, 5),
            (b"12345678", 2, 6),
            (b"abcd1234", 4, 6),
        ] {
            let mut run = Run::new(Fault::None);
            fs::write(run.stage(0), b"file").unwrap();
            fs::create_dir(run.stage(1)).unwrap();
            fs::write(run.stage(1).join("keep"), b"dir").unwrap();
            let mut reader = run.source(data);
            let result = run.split(&mut reader, data.len() as u64, |_| {}).unwrap();
            assert_eq!(
                run.attempts,
                [
                    (run.stage(0), first),
                    (run.stage(1), first),
                    (run.stage(2), first)
                ]
            );
            assert_eq!(run.reads.get(), reads);
            assert_eq!(bytes(&run.stage(0)), b"file");
            assert_eq!(bytes(&run.stage(1).join("keep")), b"dir");
            assert_eq!(
                run.stage(2).symlink_metadata().unwrap_err().kind(),
                ErrorKind::NotFound
            );
            verify_bundle(&result.bundle_path, None, |_| {}).unwrap();
        }
    }

    #[test]
    fn stage_exhaustion_and_non_collision() {
        for fault in [Fault::None, Fault::Stage] {
            let mut run = Run::new(fault);
            let count = if fault == Fault::None { 64 } else { 1 };
            if count == 64 {
                for n in 0..64 {
                    fs::write(run.stage(n), b"keep").unwrap();
                }
            }
            let before = files(&run.dir);
            let mut reader = run.source(b"12345678");
            let err = run
                .split(&mut reader, 8, |_| panic!("unexpected progress"))
                .unwrap_err();
            if count == 64 {
                let expected = fs::create_dir(run.stage(63)).unwrap_err();
                assert!(
                    matches!(&err,ChunkerError::Io(e) if e.raw_os_error()==expected.raw_os_error())
                );
                assert_io(err, ErrorKind::AlreadyExists, &expected.to_string());
            } else {
                assert_io(err, ErrorKind::Other, "stage");
            }
            assert_eq!(
                run.attempts,
                (0..count).map(|i| (run.stage(i), 2)).collect::<Vec<_>>()
            );
            assert_eq!(files(&run.dir), before);
            verify_bundle(&run.dir, None, |_| {}).unwrap();
        }
    }

    #[test]
    fn stage_foreign_children_survive_cleanup() {
        for (fault, child) in [
            (Fault::OccupiedChunk, "part-0001.chk.tmp"),
            (Fault::OccupiedManifest, "manifest.json.tmp"),
            (Fault::Foreign, "keep"),
        ] {
            let mut run = Run::new(fault);
            let mut reader = run.source(b"12345678");
            let mut events = vec![];
            let result = run.split(&mut reader, 8, |e| events.push(e.bytes_processed));
            let path = run.stage(0).join(child);
            if fault == Fault::Foreign {
                result.unwrap();
                assert_eq!(bytes(&run.dir.join("part-0000.chk")), b"1234");
            } else {
                assert_io(
                    result.unwrap_err(),
                    ErrorKind::AlreadyExists,
                    &format!(
                        "Temporary file already exists: {}. If it is a leftover from an earlier run, remove it and retry.",
                        path.display()
                    ),
                );
                for (name, expected) in &run.original {
                    assert_eq!(bytes(&run.dir.join(name)), *expected);
                }
            }
            assert_eq!(
                events,
                if fault == Fault::OccupiedChunk {
                    vec![2, 4]
                } else {
                    vec![2, 4, 6, 8]
                }
            );
            assert_eq!(
                files(&run.stage(0)),
                BTreeMap::from([(child.into(), b"foreign".to_vec())])
            );
            verify_bundle(&run.dir, None, |_| {}).unwrap();
        }
    }

    #[test]
    fn failed_writes_sync_and_manifest_preparation() {
        for (fault, message, progress, syncs, preparations) in [
            (Fault::Write, "write", vec![2, 4], 1, 0),
            (Fault::Sync, "sync", vec![2, 4, 6], 2, 0),
            (Fault::Prepare, "prepare", vec![2, 4, 6, 8], 2, 1),
            (Fault::ManifestSync, "manifest sync", vec![2, 4, 6, 8], 2, 1),
            (Fault::Limit, "limit", vec![2, 4, 6, 8], 2, 1),
        ] {
            let mut run = Run::new(fault);
            let mut reader = run.source(b"12345678");
            let mut events = vec![];
            let err = run
                .split(&mut reader, 8, |e| events.push(e.bytes_processed))
                .unwrap_err();
            if fault == Fault::Limit {
                assert!(matches!(err, ChunkerError::InvalidManifest(_)));
                assert_eq!(
                    err.to_string(),
                    "Invalid manifest: Manifest exceeds the 33554432-byte size limit"
                );
            } else {
                assert_io(err, ErrorKind::Other, message);
            }
            assert_eq!(events, progress);
            assert_eq!((run.syncs, run.preparations), (syncs, preparations));
            assert!(run.install.is_empty());
            run.intact();
        }
    }

    #[test]
    fn staged_files_cleaned_on_unwind_and_mid_chunk_cancel() {
        for unwind in [false, true] {
            let mut run = Run::new(Fault::None);
            let mut reader = run.source(b"12345678");
            let token = run.token.clone();
            let mut progress = vec![];
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run.split(&mut reader, 8, |e| {
                    progress.push(e.bytes_processed);
                    if e.bytes_processed == 6 {
                        if unwind {
                            panic!("stop while writing");
                        }
                        token.store(true, Ordering::Relaxed);
                    }
                })
            }));
            if unwind {
                assert_eq!(
                    result.unwrap_err().downcast_ref::<&str>(),
                    Some(&"stop while writing")
                );
            } else {
                cancelled(result.unwrap().unwrap_err());
            }
            assert_eq!(progress, [2, 4, 6]);
            assert_eq!((run.reads.get(), run.syncs, run.preparations), (4, 1, 0));
            run.intact();
        }
    }

    #[test]
    fn final_write_cancel_precedes_manifest_but_not_probe() {
        for fault in [Fault::None, Fault::ProbeError] {
            let mut run = Run::new(fault);
            let mut reader = run.source(b"12345678");
            let token = run.token.clone();
            let mut events = vec![];
            let err = run
                .split(&mut reader, 8, |e| {
                    events.push(e.bytes_processed);
                    if e.bytes_processed == 8 {
                        token.store(true, Ordering::Relaxed);
                    }
                })
                .unwrap_err();
            if fault == Fault::ProbeError {
                assert_io(err, ErrorKind::Other, "probe");
            } else {
                cancelled(err);
            }
            assert_eq!(events, [2, 4, 6, 8]);
            assert_eq!((run.reads.get(), run.preparations), (6, 0));
            assert!(run.install.is_empty());
            run.intact();
        }
    }

    #[test]
    fn empty_probe_cancellation_before_cleanup_or_stage() {
        for fresh in [true, false] {
            let mut run = Run::new(Fault::ProbeCancel);
            if fresh {
                for name in run.original.keys() {
                    fs::remove_file(run.dir.join(name)).unwrap();
                }
            }
            let before = files(&run.dir);
            let mut reader = run.source(b"");
            let token = run.token.clone();
            let root = run.root.path().to_owned();
            let mut cleanups = 0;
            let err = split_with_reader_and_limit(
                &mut reader,
                None,
                "file",
                0,
                4,
                2,
                &root,
                Some(&token),
                |_| panic!("unexpected progress"),
                MAX_MANIFEST_BYTES,
                |_, _| {
                    cleanups += 1;
                    Ok(())
                },
                &mut run,
            )
            .unwrap_err();
            cancelled(err);
            assert_eq!(
                (run.reads.get(), run.spaces, cleanups, run.preparations),
                (1, 1, 0, 0)
            );
            assert!(run.attempts.is_empty());
            assert_eq!(files(&run.dir), before);
            if !fresh {
                run.intact();
            }
        }
    }

    #[test]
    fn cancellation_after_manifest_close() {
        for data in [&b"12345678"[..], b"", b"abcdefgh"] {
            let mut run = Run::new(Fault::BeforeSwitch);
            let mut reader = run.source(data);
            let mut events = vec![];
            let err = run
                .split(&mut reader, data.len() as u64, |e| {
                    events.push(e.bytes_processed)
                })
                .unwrap_err();
            cancelled(err);
            assert_eq!(
                events,
                match data {
                    b"" => vec![],
                    b"abcdefgh" => vec![4, 8],
                    _ => vec![2, 4, 6, 8],
                }
            );
            assert_eq!(run.preparations, 1);
            assert!(run.install.is_empty());
            run.intact();
        }
    }

    #[test]
    fn installation_order_and_failures_win_over_late_cancel() {
        use Fault::{Publish, RemoveManifest, SecondRename, ShortWrite, Surplus};
        let order = [
            "manifest.json",
            "part-0000.chk",
            "part-0001.chk",
            "part-10000.chk",
            "manifest.json",
        ];
        for (fault, steps) in [
            (RemoveManifest, 1),
            (SecondRename, 3),
            (Surplus, 4),
            (Publish, 5),
            (ShortWrite, 5),
        ] {
            let mut run = Run::new(fault);
            run.late_cancel = true;
            fs::write(run.dir.join("part-10000.chk"), b"extra").unwrap();
            let mut expected = files(&run.dir);
            let mut reader = run.source(b"12345678");
            let mut events = vec![];
            let result = run.split(&mut reader, 8, |e| events.push(e.bytes_processed));
            assert_eq!(events, [2, 4, 6, 8]);
            assert_eq!(run.install, order[..steps]);
            assert!(run.token.load(Ordering::Relaxed));
            assert_eq!(run.reads_at_switch, Some(6));
            assert_eq!(run.reads.get(), 6);
            assert_eq!((run.syncs, run.preparations), (2, 1));
            if steps > 1 {
                expected.remove("manifest.json");
                expected.insert(order[1].into(), b"1234".to_vec());
            }
            if steps > 3 {
                expected.insert(order[2].into(), b"5678".to_vec());
            }
            if steps > 4 {
                expected.remove(order[3]);
            }
            if fault == ShortWrite {
                assert_eq!(result.unwrap().reused_chunks, 0);
                assert_eq!(run.writes.get(), 8);
                expected.insert(
                    "manifest.json".into(),
                    bytes(&run.dir.join("manifest.json")),
                );
            } else {
                assert_io(result.unwrap_err(), ErrorKind::Other, "installation");
            }
            assert_eq!(files(&run.dir), expected);
            if fault == RemoveManifest || fault == ShortWrite {
                verify_bundle(&run.dir, None, |_| {}).unwrap();
            }
        }
    }

    #[test]
    fn empty_orphan_cancellation_boundary() {
        for before in [true, false] {
            let mut run = Run::new(if before {
                Fault::BeforeSwitch
            } else {
                Fault::None
            });
            for name in run.original.keys() {
                fs::remove_file(run.dir.join(name)).unwrap();
            }
            fs::write(run.dir.join("part-0099.chk"), b"orphan").unwrap();
            run.original = files(&run.dir);
            run.late_cancel = !before;
            let mut reader = run.source(b"");
            let result = run.split(&mut reader, 0, |_| panic!("unexpected progress"));
            assert_eq!((run.reads.get(), run.preparations), (1, 1));
            assert!(run.token.load(Ordering::Relaxed));
            if before {
                cancelled(result.unwrap_err());
                assert!(run.install.is_empty());
                assert_eq!(files(&run.dir), run.original);
            } else {
                assert_eq!(run.install, ["part-0099.chk", "manifest.json"]);
                result.unwrap();
                assert_eq!(files(&run.dir).len(), 1);
                verify_bundle(&run.dir, None, |_| {}).unwrap();
            }
        }
    }

    mod folders {
        use super::*;
        use std::collections::VecDeque;

        const NAME: &str = "trip.bin.chunks";
        const OTHER: &str = "Trip.bin.chunks";

        // Script otherwise unreachable lookup results without changing a live path.
        #[derive(Default)]
        struct Folders {
            lookups: VecDeque<io::Result<Option<Metadata>>>,
            prefix: Option<io::Result<bool>>,
            open_error: Option<io::Error>,
            names: VecDeque<io::Result<OsString>>,
            pulls: usize,
            limit: usize,
            calls: Vec<(&'static str, PathBuf)>,
            tree_error: Option<io::Error>,
        }
        impl Folders {
            fn existing(dir: &Path, names: &[&str], limit: usize) -> Self {
                Self {
                    lookups: [Ok(Some(dir.symlink_metadata().unwrap()))].into(),
                    names: names.iter().map(|s| Ok(OsString::from(s))).collect(),
                    limit,
                    ..Self::default()
                }
            }
            fn record(&mut self, what: &'static str, path: &Path) {
                assert!(self.calls.len() < 8, "folder operation limit exceeded");
                self.calls.push((what, path.to_owned()));
            }
            fn check(&self, expected: &[(&str, &Path)], pulls: usize) {
                let actual: Vec<_> = self
                    .calls
                    .iter()
                    .map(|(op, path)| (*op, path.as_os_str()))
                    .collect();
                let expected: Vec<_> = expected
                    .iter()
                    .map(|(op, path)| (*op, path.as_os_str()))
                    .collect();
                assert_eq!(actual, expected);
                assert_eq!(self.pulls, pulls);
                assert!(self.lookups.is_empty(), "missing lookup");
            }
        }
        impl SplitIo for Folders {
            fn folder_lookup(&mut self, dir: &Path) -> io::Result<Option<Metadata>> {
                self.record("lookup", dir);
                self.lookups
                    .pop_front()
                    .expect("extra generated entry lookup")
            }
            fn parent_names(
                &mut self,
                parent: &Path,
            ) -> io::Result<impl Iterator<Item = io::Result<OsString>>> {
                self.record("list", parent);
                if let Some(e) = self.open_error.take() {
                    return Err(e);
                }
                Ok(std::iter::from_fn(move || {
                    self.pulls += 1;
                    assert!(
                        self.pulls <= self.limit,
                        "read past first match or listing error"
                    );
                    self.names.pop_front()
                }))
            }
            fn prefix_is_dir(&mut self, path: &Path) -> io::Result<bool> {
                self.record("prefix", path);
                self.prefix.take().expect("unexpected prefix check")
            }
            fn create_tree(&mut self, path: &Path) -> io::Result<()> {
                self.record("tree", path);
                if let Some(e) = self.tree_error.take() {
                    return Err(e);
                }
                Disk.create_tree(path)
            }
            fn create_folder(&mut self, path: &Path) -> io::Result<()> {
                self.record("exclusive", path);
                Disk.create_folder(path)
            }
            fn bundle_entries(
                &mut self,
                path: &Path,
            ) -> io::Result<impl Iterator<Item = io::Result<fs::DirEntry>>> {
                self.record("members", path);
                fs::read_dir(path)
            }
            fn open(&mut self, _: &Path) -> io::Result<File> {
                panic!("candidate opened before folder acceptance")
            }
            fn space(&mut self, _: &Path, _: u64, _: u64, _: u64) -> Result<(), ChunkerError> {
                panic!("unexpected space check")
            }
            fn create_stage(&mut self, _: &Path) -> io::Result<()> {
                panic!("unexpected staging")
            }
            fn remove(&mut self, _: &Path) -> io::Result<()> {
                panic!("unexpected removal")
            }
            fn rename(&mut self, _: &Path, _: &Path) -> io::Result<()> {
                panic!("unexpected installation")
            }
        }

        fn conflict_error(err: io::Error, dir: &Path) {
            assert_io(
                err.into(),
                ErrorKind::AlreadyExists,
                &format!(
                    "A bundle folder already exists with a different spelling: {}. Choose another output folder to keep both backups, or match the existing spelling to resume or replace it.",
                    dir.display()
                ),
            );
        }
        fn native(err: io::Error, expected: io::Error) {
            assert_eq!(err.raw_os_error(), expected.raw_os_error());
            assert_io(err.into(), expected.kind(), &expected.to_string());
        }

        #[cfg(windows)]
        mod unc {
            use super::*;

            const SERVER: &str = r"\\server";
            const VERBATIM: &str = r"\\?\UNC\server";

            // Only parse network paths. Script lookup and stop even a mistaken
            // attempt to create the parent before it can reach the filesystem.
            fn scripted(entry: io::Result<Option<Metadata>>) -> Folders {
                Folders {
                    lookups: [entry].into(),
                    tree_error: Some(io::Error::other("unexpected directory creation")),
                    ..Default::default()
                }
            }

            fn unsupported(server: &str, existing: bool) {
                let local = tempfile::tempdir().unwrap();
                let mut ops = scripted(Ok(
                    existing.then(|| local.path().symlink_metadata().unwrap())
                ));
                let output = Path::new(server);
                let dir = output.join(NAME);
                assert_eq!(dir.file_name(), None);
                assert_eq!(dir.parent(), None);
                let mut progress = 0;
                let err = split_with_reader_and_limit(
                    &mut ZeroIoPanicReader,
                    None,
                    "trip.bin",
                    3,
                    3,
                    1,
                    output,
                    None,
                    |_| progress += 1,
                    MAX_MANIFEST_BYTES,
                    |_, _| panic!("unexpected cleanup"),
                    &mut ops,
                )
                .unwrap_err();
                ops.check(&[("lookup", &dir)], 0);
                assert_eq!(progress, 0);
                assert_io(
                    err,
                    ErrorKind::InvalidInput,
                    &format!(
                        r"Unsupported Split bundle path (no final folder name): {server}\trip.bin.chunks"
                    ),
                );
            }

            #[test]
            fn existing_share_root() {
                unsupported(SERVER, true);
            }

            #[test]
            fn missing_share_root() {
                unsupported(SERVER, false);
            }

            #[test]
            fn existing_verbatim_share_root() {
                unsupported(VERBATIM, true);
            }

            #[test]
            fn missing_verbatim_share_root() {
                unsupported(VERBATIM, false);
            }

            #[test]
            fn lookup_and_blocker_errors_win() {
                let tmp = tempfile::tempdir().unwrap();
                let file = tmp.path().join("blocker");
                fs::write(&file, b"blocker").unwrap();
                for server in [SERVER, VERBATIM] {
                    let dir = Path::new(server).join(NAME);
                    let mut ops = scripted(Err(io::Error::from_raw_os_error(5)));
                    native(
                        ensure_bundle(&dir, &mut ops).unwrap_err(),
                        io::Error::from_raw_os_error(5),
                    );
                    ops.check(&[("lookup", &dir)], 0);

                    let mut ops = scripted(Ok(Some(file.symlink_metadata().unwrap())));
                    ops.tree_error = Some(fs::create_dir_all(&file).unwrap_err());
                    native(
                        ensure_bundle(&dir, &mut ops).unwrap_err(),
                        fs::create_dir_all(&file).unwrap_err(),
                    );
                    ops.check(&[("lookup", &dir), ("tree", &dir)], 0);
                }
            }

            #[test]
            fn valid_share_parents() {
                for server in [SERVER, VERBATIM] {
                    let share = format!(r"{server}\share");
                    let parent = format!(r"{share}\");
                    for output in [&share, &parent] {
                        let dir = Path::new(output).join(NAME);
                        assert_eq!(dir.file_name().unwrap(), NAME);
                        let mut ops = Folders {
                            names: [Ok(OTHER.into()), Ok(NAME.into())].into(),
                            limit: 2,
                            ..Default::default()
                        };
                        require_folder_spelling(&dir, &mut ops).unwrap();
                        ops.check(&[("list", Path::new(&parent))], 2);

                        // Stop at the simulated parent operation, before disk access.
                        let mut ops = scripted(Ok(None));
                        ops.tree_error =
                            Some(io::Error::new(ErrorKind::PermissionDenied, "parent denied"));
                        let err = ensure_bundle(&dir, &mut ops).unwrap_err();
                        assert_io(err.into(), ErrorKind::PermissionDenied, "parent denied");
                        ops.check(&[("lookup", &dir), ("tree", Path::new(&parent))], 0);
                    }
                }
            }
        }

        #[test]
        fn exact_hit_stops_listing() {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join(NAME);
            fs::create_dir(&dir).unwrap();
            for (names, pulls) in [
                (vec![NAME], 1),
                (vec![NAME, OTHER], 1),
                (vec![OTHER, NAME], 2),
            ] {
                let mut ops = Folders::existing(&dir, &names, pulls);
                ops.names.push_back(Err(io::Error::other("past exact hit")));
                ensure_bundle(&dir, &mut ops).unwrap();
                ops.check(&[("lookup", &dir), ("list", tmp.path())], pulls);
            }
        }

        #[test]
        fn exhaustion_is_a_conflict() {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join(NAME);
            fs::create_dir(&dir).unwrap();
            for names in [
                vec![OTHER],
                vec![],
                vec!["trip.bin.CHUNKS", "trip.bin", "unrelated"],
            ] {
                let mut ops = Folders::existing(&dir, &names, names.len() + 1);
                conflict_error(ensure_bundle(&dir, &mut ops).unwrap_err(), &dir);
                ops.check(&[("lookup", &dir), ("list", tmp.path())], names.len() + 1);
            }
        }

        #[cfg(any(unix, windows))]
        #[test]
        fn native_names_are_not_lossy() {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join("\u{fffd}.chunks");
            fs::create_dir(&dir).unwrap();
            let mut ops = Folders::existing(&dir, &[], 3);
            for n in [0u8, 1] {
                #[cfg(windows)]
                let mut name = {
                    use std::os::windows::ffi::OsStringExt;
                    OsString::from_wide(&[0xd800 + u16::from(n)])
                };
                #[cfg(unix)]
                let mut name = {
                    use std::os::unix::ffi::OsStringExt;
                    OsString::from_vec(vec![0xfe + n])
                };
                name.push(".chunks");
                assert_eq!(name.to_string_lossy(), "\u{fffd}.chunks");
                ops.names.push_back(Ok(name));
            }
            conflict_error(ensure_bundle(&dir, &mut ops).unwrap_err(), &dir);
            ops.check(&[("lookup", &dir), ("list", tmp.path())], 3);
        }

        #[test]
        fn listing_failures_win_before_match() {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join(NAME);
            fs::create_dir(&dir).unwrap();
            let mut ops = Folders::existing(&dir, &[NAME], 0);
            ops.open_error = Some(io::Error::new(ErrorKind::PermissionDenied, "parent denied"));
            let err = ensure_bundle(&dir, &mut ops).unwrap_err();
            assert_io(err.into(), ErrorKind::PermissionDenied, "parent denied");
            ops.check(&[("lookup", &dir), ("list", tmp.path())], 0);
            let mut ops = Folders::existing(&dir, &[OTHER, NAME], 2);
            let missing = tmp.path().join("missing");
            ops.names
                .insert(1, Err(fs::metadata(&missing).unwrap_err()));
            native(
                ensure_bundle(&dir, &mut ops).unwrap_err(),
                fs::metadata(&missing).unwrap_err(),
            );
            ops.check(&[("lookup", &dir), ("list", tmp.path())], 2);
        }

        #[test]
        fn conflict_stops_before_members_and_data() {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join(NAME);
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join("part-0000.chk"), b"OLD").unwrap();
            fs::write(dir.join("manifest.json.tmp"), b"marker").unwrap();
            let before = files(&dir);
            let mut ops = Folders::existing(&dir, &[OTHER], 2);
            let mut progress = 0;
            let err = split_with_reader_and_limit(
                &mut ZeroIoPanicReader,
                None,
                "trip.bin",
                3,
                3,
                1,
                tmp.path(),
                None,
                |_| progress += 1,
                MAX_MANIFEST_BYTES,
                clean_fresh_orphans,
                &mut ops,
            )
            .unwrap_err();
            let ChunkerError::Io(inner) = err else {
                panic!("unexpected error {err:?}")
            };
            conflict_error(inner, &dir);
            assert_eq!(progress, 0);
            assert_eq!(files(&dir), before);
            ops.check(&[("lookup", &dir), ("list", tmp.path())], 2);
        }

        #[test]
        fn prefix_failure_prevents_any_creation() {
            let tmp = tempfile::tempdir().unwrap();
            let old = tmp.path().join(OTHER);
            fs::create_dir(&old).unwrap();
            fs::write(old.join("manifest.json.tmp"), b"marker").unwrap();
            let before = files(&old);
            for prefix in [
                old.join("missing/../.."),
                tmp.path().join("known/../missing/.."),
            ] {
                let dir = prefix.join("tail").join(NAME);
                for kind in [
                    ErrorKind::NotFound,
                    ErrorKind::PermissionDenied,
                    ErrorKind::NotADirectory,
                ] {
                    let mut ops = Folders {
                        lookups: [Ok(None)].into(),
                        prefix: Some(if kind == ErrorKind::NotADirectory {
                            Ok(false)
                        } else {
                            Err(io::Error::new(kind, "prefix unavailable"))
                        }),
                        ..Default::default()
                    };
                    let err = ensure_bundle(&dir, &mut ops).unwrap_err();
                    if kind == ErrorKind::NotADirectory {
                        native(err, kind.into());
                    } else {
                        assert_io(err.into(), kind, "prefix unavailable");
                    }
                    ops.check(&[("lookup", &dir), ("prefix", &prefix)], 0);
                    assert_eq!(files(&old), before);
                    assert!(!old.join("missing").try_exists().unwrap());
                }
            }
        }

        #[test]
        fn exclusive_creation_skips_listing() {
            let tmp = tempfile::tempdir().unwrap();
            fs::create_dir(tmp.path().join("known")).unwrap();
            for nested in [false, true] {
                let prefix = tmp.path().join("known/..");
                let parent = if nested {
                    prefix.join("new/sub")
                } else {
                    tmp.path().join("plain")
                };
                let dir = parent.join(NAME);
                let mut ops = Folders {
                    lookups: [Ok(None), Ok(None)].into(),
                    prefix: nested.then_some(Ok(true)),
                    open_error: Some(io::Error::other("must not list")),
                    ..Default::default()
                };
                ensure_bundle(&dir, &mut ops).unwrap();
                let mut calls = vec![("lookup", dir.as_path())];
                if nested {
                    calls.push(("prefix", &prefix));
                }
                calls.extend([
                    ("tree", parent.as_path()),
                    ("lookup", &dir),
                    ("exclusive", &dir),
                ]);
                ops.check(&calls, 0);
                assert!(dir.symlink_metadata().unwrap().is_dir());
            }
        }

        #[test]
        fn exclusive_collision_is_not_adopted() {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join(NAME);
            fs::create_dir(&dir).unwrap();
            let expected = fs::create_dir(&dir).unwrap_err();
            let mut ops = Folders {
                lookups: [Ok(None), Ok(None)].into(),
                ..Default::default()
            };
            native(ensure_bundle(&dir, &mut ops).unwrap_err(), expected);
            ops.check(
                &[
                    ("lookup", &dir),
                    ("tree", tmp.path()),
                    ("lookup", &dir),
                    ("exclusive", &dir),
                ],
                0,
            );
        }

        #[test]
        fn lookup_and_parent_creation_errors() {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join(NAME);
            for step in 0..3 {
                let mut ops = Folders::default();
                let denied = io::Error::new(ErrorKind::PermissionDenied, "lookup denied");
                let mut calls = vec![("lookup", dir.as_path())];
                if step == 0 {
                    ops.lookups.push_back(Err(denied));
                } else {
                    ops.lookups.push_back(Ok(None));
                    calls.push(("tree", tmp.path()));
                    if step == 1 {
                        ops.tree_error = Some(denied);
                    } else {
                        ops.lookups.push_back(Err(denied));
                        calls.push(("lookup", &dir));
                    }
                }
                let err = ensure_bundle(&dir, &mut ops).unwrap_err();
                assert_io(err.into(), ErrorKind::PermissionDenied, "lookup denied");
                ops.check(&calls, 0);
                assert!(!dir.try_exists().unwrap());
            }
        }

        #[test]
        fn newly_visible_directory_requires_listing() {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join(NAME);
            fs::create_dir(&dir).unwrap();
            for (name, pulls) in [(OTHER, 2), (NAME, 1)] {
                let mut ops = Folders::existing(&dir, &[name], pulls);
                ops.lookups.push_front(Ok(None));
                let result = ensure_bundle(&dir, &mut ops);
                if name == NAME {
                    result.unwrap();
                } else {
                    conflict_error(result.unwrap_err(), &dir);
                }
                ops.check(
                    &[
                        ("lookup", &dir),
                        ("tree", tmp.path()),
                        ("lookup", &dir),
                        ("list", tmp.path()),
                    ],
                    pulls,
                );
            }
        }

        #[test]
        fn blocker_on_either_lookup_uses_native_error() {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join(NAME);
            fs::write(&dir, b"blocker").unwrap();
            let control = tmp.path().join("control");
            fs::write(&control, b"x").unwrap();
            for second in [false, true] {
                let mut ops = Folders::existing(&dir, &[], 0);
                let mut calls = vec![("lookup", dir.as_path())];
                if second {
                    ops.lookups.push_front(Ok(None));
                    calls.extend([("tree", tmp.path()), ("lookup", &dir)]);
                }
                calls.push(("tree", &dir));
                native(
                    ensure_bundle(&dir, &mut ops).unwrap_err(),
                    fs::create_dir_all(&control).unwrap_err(),
                );
                ops.check(&calls, 0);
                assert_eq!(bytes(&dir), b"blocker");
            }
        }

        #[test]
        fn final_directory_check_precedes_member_listing() {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join(NAME);
            fs::write(&path, b"blocker").unwrap();
            // Simulate an earlier directory result; the actual final lookup sees a file.
            let mut ops = Folders::existing(tmp.path(), &[NAME], 1);
            let err = ensure_bundle(&path, &mut ops).unwrap_err();
            native(err, ErrorKind::NotADirectory.into());
            ops.check(&[("lookup", &path), ("list", tmp.path())], 1);
            assert_eq!(bytes(&path), b"blocker");
        }

        #[test]
        fn unexpected_blocker_creation_success_still_stops() {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join(NAME);
            fs::create_dir(&dir).unwrap();
            let blocker = tmp.path().join("control");
            fs::write(&blocker, b"x").unwrap();
            let mut ops = Folders::existing(&blocker, &[], 0);
            native(
                ensure_bundle(&dir, &mut ops).unwrap_err(),
                ErrorKind::NotADirectory.into(),
            );
            ops.check(&[("lookup", &dir), ("tree", &dir)], 0);
        }

        #[cfg(any(unix, windows))]
        #[test]
        fn link_on_either_lookup_precedes_listing() {
            let tmp = tempfile::tempdir().unwrap();
            let target = tmp.path().join("outside");
            fs::create_dir(&target).unwrap();
            let dir = tmp.path().join(NAME);
            #[cfg(windows)]
            let result = std::os::windows::fs::symlink_dir(&target, &dir);
            #[cfg(unix)]
            let result = std::os::unix::fs::symlink(&target, &dir);
            if let Err(e) = result {
                if e.kind() == ErrorKind::Unsupported
                    || (cfg!(windows) && e.raw_os_error() == Some(1314))
                {
                    writeln!(io::stderr().lock(), "skipped link control {dir:?}: {e:?}").unwrap();
                    return;
                }
                panic!("link fixture: {e}");
            }
            for second in [false, true] {
                let mut ops = Folders::existing(&dir, &[], 0);
                let mut calls = vec![("lookup", dir.as_path())];
                if second {
                    ops.lookups.push_front(Ok(None));
                    calls.extend([("tree", tmp.path()), ("lookup", &dir)]);
                }
                let err = ensure_bundle(&dir, &mut ops).unwrap_err();
                assert_io(
                    err.into(),
                    ErrorKind::InvalidData,
                    &format!(
                        "Split bundle directory must not be a link: {}",
                        dir.display()
                    ),
                );
                ops.check(&calls, 0);
                assert!(dir.symlink_metadata().unwrap().is_symlink());
                assert!(files(&target).is_empty());
            }
            #[cfg(windows)]
            for server in [r"\\server", r"\\?\UNC\server"] {
                let root = Path::new(server).join(NAME);
                let mut ops = Folders::existing(&dir, &[], 0);
                ops.tree_error = Some(io::Error::other("unexpected directory creation"));
                let err = ensure_bundle(&root, &mut ops).unwrap_err();
                assert_io(
                    err.into(),
                    ErrorKind::InvalidData,
                    &format!(
                        "Split bundle directory must not be a link: {}",
                        root.display()
                    ),
                );
                ops.check(&[("lookup", &root)], 0);
            }
            let mut ops = Folders::existing(&target, &[NAME], 1);
            let err = ensure_bundle(&dir, &mut ops).unwrap_err();
            assert_io(
                err.into(),
                ErrorKind::InvalidData,
                &format!(
                    "Split bundle directory must not be a link: {}",
                    dir.display()
                ),
            );
            ops.check(&[("lookup", &dir), ("list", tmp.path())], 1);
        }
    }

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
        let token = Arc::new(AtomicBool::new(false));
        let mut reader = EmptyProbeReader::default();

        let result = split_with_reader_and_limit(
            &mut reader,
            None,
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
                assert!(files(path).is_empty());
                clean_orphan_chunks(path, start_index)?;
                token.store(true, Ordering::Relaxed);
                Ok(())
            },
            &mut Disk,
        );

        let error =
            result.expect_err("cancellation after orphan cleanup must prevent manifest save");
        assert!(matches!(error, ChunkerError::Cancelled), "{error:?}");
        assert_eq!(error.to_string(), "Operation cancelled by user");
        assert_eq!(reader.read_calls, 1);
        assert!(token.load(Ordering::Relaxed));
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
            None,
            "injected.bin",
            payload.len() as u64,
            400,
            512,
            dir.path(),
            None,
            |_| progress_over += 1,
            exact_len - 1,
            clean_orphan_chunks,
            &mut Disk,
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
            None,
            "injected.bin",
            payload.len() as u64,
            400,
            512,
            dir.path(),
            None,
            |_| {},
            exact_len,
            clean_orphan_chunks,
            &mut Disk,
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
