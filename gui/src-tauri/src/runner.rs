use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use chunker_core::merge::merge_confirmed_file;
use chunker_core::{
    ChunkerError, OperationKind, ProgressEvent, merge_bundle, safe_parent, split_file,
    verify_bundle,
};
use serde::Serialize;

use crate::error::GuiError;

pub const PROGRESS_THROTTLE_INTERVAL: Duration = Duration::from_millis(75);
const BYTES_PER_MIB: u64 = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum GuiOperation {
    Split,
    Verify,
    Merge,
}

impl From<OperationKind> for GuiOperation {
    fn from(value: OperationKind) -> Self {
        match value {
            OperationKind::Split => Self::Split,
            OperationKind::Verify => Self::Verify,
            OperationKind::Merge => Self::Merge,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProgressPayload {
    pub operation: GuiOperation,
    pub current_chunk: usize,
    pub total_chunks: usize,
    pub bytes_processed: u64,
    pub total_bytes: u64,
}

impl ProgressPayload {
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn display_chunk_one_based(&self) -> usize {
        if self.total_chunks == 0 {
            0
        } else {
            self.current_chunk.saturating_add(1).min(self.total_chunks)
        }
    }
}

impl From<&ProgressEvent> for ProgressPayload {
    fn from(event: &ProgressEvent) -> Self {
        Self {
            operation: GuiOperation::from(event.operation),
            current_chunk: event.current_chunk,
            total_chunks: event.total_chunks,
            bytes_processed: event.bytes_processed,
            total_bytes: event.total_bytes,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SplitResult {
    pub bundle_path: PathBuf,
    pub reused_chunks: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyResult {
    pub bundle_path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeResult {
    pub destination_path: PathBuf,
}

// Only the exact field can identify a file. A lossy spelling is for display only.
fn serialize_success<S: serde::Serializer>(
    serializer: S,
    key: &'static str,
    path: &Path,
    reused_chunks: Option<usize>,
) -> Result<S::Ok, S::Error> {
    use serde::ser::SerializeMap;

    let exact = path.to_str();
    let mut result = serializer.serialize_map(None)?;
    result.serialize_entry(key, &exact)?;
    if let Some(count) = reused_chunks {
        result.serialize_entry("reused_chunks", &count)?;
    }
    if exact.is_none() {
        result.serialize_entry("display_path", &path.to_string_lossy())?;
    }
    result.end()
}

impl Serialize for SplitResult {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serialize_success(
            serializer,
            "bundle_path",
            &self.bundle_path,
            Some(self.reused_chunks),
        )
    }
}

impl Serialize for VerifyResult {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serialize_success(serializer, "bundle_path", &self.bundle_path, None)
    }
}

impl Serialize for MergeResult {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serialize_success(serializer, "destination_path", &self.destination_path, None)
    }
}

pub trait ProgressSink {
    fn emit(&mut self, payload: ProgressPayload);
}

#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Default)]
pub struct VecProgressSink {
    pub events: Vec<ProgressPayload>,
}

impl ProgressSink for VecProgressSink {
    fn emit(&mut self, payload: ProgressPayload) {
        self.events.push(payload);
    }
}

pub struct ThrottledProgress<'a, C = fn() -> Instant> {
    sink: &'a mut dyn ProgressSink,
    clock: C,
    last_emit_at: Option<Instant>,
    last_chunk: Option<usize>,
}

impl<'a> ThrottledProgress<'a, fn() -> Instant> {
    pub fn new(sink: &'a mut dyn ProgressSink) -> Self {
        Self::with_clock(sink, Instant::now)
    }
}

impl<'a, C> ThrottledProgress<'a, C>
where
    C: FnMut() -> Instant,
{
    pub fn with_clock(sink: &'a mut dyn ProgressSink, clock: C) -> Self {
        Self {
            sink,
            clock,
            last_emit_at: None,
            last_chunk: None,
        }
    }

    pub fn on_event(&mut self, event: &ProgressEvent) {
        let now = (self.clock)();
        let should_emit = match (self.last_emit_at, self.last_chunk) {
            (None, _) => true,
            (Some(prev_at), prev_chunk) => {
                now.saturating_duration_since(prev_at) >= PROGRESS_THROTTLE_INTERVAL
                    || prev_chunk != Some(event.current_chunk)
                    || event.bytes_processed == event.total_bytes
            }
        };
        if should_emit {
            self.last_emit_at = Some(now);
            self.last_chunk = Some(event.current_chunk);
            self.sink.emit(ProgressPayload::from(event));
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownTarget {
    CloseWindow,
    ExitApp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownDecision {
    ProceedNow,
    DeferAndCancel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum ShutdownPhase {
    #[default]
    None,
    Pending(ShutdownTarget),
    Ready(ShutdownTarget),
    Forced,
    Consumed,
}

#[derive(Debug)]
struct ActiveJob {
    id: u64,
    token: Arc<AtomicBool>,
}

#[derive(Debug, Default)]
struct LifecycleState {
    next_job_id: u64,
    active: Option<ActiveJob>,
    shutdown: ShutdownPhase,
}

#[derive(Debug)]
pub struct JobGuard {
    job_id: u64,
    token: Arc<AtomicBool>,
    close_on_finish: Arc<AtomicBool>,
    state: Arc<Mutex<LifecycleState>>,
}

impl JobGuard {
    pub fn cancel_token(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.token)
    }
}

impl Drop for JobGuard {
    fn drop(&mut self) {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if guard
            .active
            .as_ref()
            .is_some_and(|job| job.id == self.job_id)
        {
            guard.active = None;
        }
        match guard.shutdown {
            ShutdownPhase::Pending(target) => {
                guard.shutdown = ShutdownPhase::Ready(target);
            }
            ShutdownPhase::Forced => {
                guard.shutdown = ShutdownPhase::Consumed;
                self.close_on_finish.store(false, Ordering::Release);
            }
            ShutdownPhase::None | ShutdownPhase::Ready(_) | ShutdownPhase::Consumed => {}
        }
    }
}

#[derive(Debug, Clone)]
pub struct JobRunner {
    close_on_finish: Arc<AtomicBool>,
    state: Arc<Mutex<LifecycleState>>,
}

impl Default for JobRunner {
    fn default() -> Self {
        Self::new()
    }
}

impl JobRunner {
    pub fn new() -> Self {
        Self {
            close_on_finish: Arc::new(AtomicBool::new(false)),
            state: Arc::new(Mutex::new(LifecycleState::default())),
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn close_on_finish(&self) -> bool {
        self.close_on_finish.load(Ordering::Acquire)
    }

    pub fn begin_job(&self) -> Result<JobGuard, GuiError> {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if !matches!(guard.shutdown, ShutdownPhase::None) {
            return Err(GuiError::cancelled());
        }
        if guard.active.is_some() {
            return Err(GuiError::job_in_progress());
        }
        guard.next_job_id += 1;
        let job_id = guard.next_job_id;
        let token = Arc::new(AtomicBool::new(false));
        guard.active = Some(ActiveJob {
            id: job_id,
            token: Arc::clone(&token),
        });
        Ok(JobGuard {
            job_id,
            token,
            close_on_finish: Arc::clone(&self.close_on_finish),
            state: Arc::clone(&self.state),
        })
    }

    pub fn cancel(&self) {
        let guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(active) = guard.active.as_ref() {
            active.token.store(true, Ordering::Release);
        }
    }

    pub fn request_shutdown(&self, target: ShutdownTarget) -> ShutdownDecision {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        match guard.shutdown {
            ShutdownPhase::None => {
                if let Some(active) = guard.active.as_ref() {
                    let token = Arc::clone(&active.token);
                    guard.shutdown = ShutdownPhase::Pending(target);
                    self.close_on_finish.store(true, Ordering::Release);
                    token.store(true, Ordering::Release);
                    ShutdownDecision::DeferAndCancel
                } else {
                    guard.shutdown = ShutdownPhase::Consumed;
                    ShutdownDecision::ProceedNow
                }
            }
            ShutdownPhase::Pending(_) => {
                guard.shutdown = ShutdownPhase::Forced;
                self.close_on_finish.store(false, Ordering::Release);
                ShutdownDecision::ProceedNow
            }
            ShutdownPhase::Ready(ShutdownTarget::ExitApp)
                if target == ShutdownTarget::CloseWindow =>
            {
                ShutdownDecision::ProceedNow
            }
            ShutdownPhase::Ready(_) => {
                guard.shutdown = ShutdownPhase::Consumed;
                self.close_on_finish.store(false, Ordering::Release);
                ShutdownDecision::ProceedNow
            }
            ShutdownPhase::Forced | ShutdownPhase::Consumed => ShutdownDecision::ProceedNow,
        }
    }

    pub fn take_pending_shutdown(&self) -> Option<ShutdownTarget> {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if let ShutdownPhase::Ready(target) = guard.shutdown {
            guard.shutdown = ShutdownPhase::Consumed;
            self.close_on_finish.store(false, Ordering::Release);
            Some(target)
        } else {
            None
        }
    }

    pub fn execute_split(
        &self,
        input_path: &Path,
        output_dir: Option<&Path>,
        chunk_size_mib: u64,
        sink: &mut dyn ProgressSink,
    ) -> Result<SplitResult, GuiError> {
        let guard = self.begin_job()?;
        execute_split_with_guard(&guard, input_path, output_dir, chunk_size_mib, sink)
    }

    pub fn execute_verify(
        &self,
        bundle_path: &Path,
        sink: &mut dyn ProgressSink,
    ) -> Result<VerifyResult, GuiError> {
        let guard = self.begin_job()?;
        execute_verify_with_guard(&guard, bundle_path, sink)
    }

    pub fn execute_merge(
        &self,
        bundle_path: &Path,
        output_path: Option<&Path>,
        force: bool,
        sink: &mut dyn ProgressSink,
    ) -> Result<MergeResult, GuiError> {
        let guard = self.begin_job()?;
        execute_merge_with_guard(&guard, bundle_path, output_path, force, sink)
    }
}

fn resolve_split_output_dir<'a>(input_path: &'a Path, output_dir: Option<&'a Path>) -> &'a Path {
    output_dir.unwrap_or_else(|| safe_parent(input_path))
}

pub fn execute_split_with_guard(
    guard: &JobGuard,
    input_path: &Path,
    output_dir: Option<&Path>,
    chunk_size_mib: u64,
    sink: &mut dyn ProgressSink,
) -> Result<SplitResult, GuiError> {
    if chunk_size_mib == 0 {
        return Err(GuiError::from_core(ChunkerError::InvalidArgument(
            "chunk size must be at least 1 MiB".to_string(),
        )));
    }
    let chunk_size_bytes = chunk_size_mib.checked_mul(BYTES_PER_MIB).ok_or_else(|| {
        GuiError::from_core(ChunkerError::InvalidArgument(
            "chunk size is too large".to_string(),
        ))
    })?;

    let resolved_output_dir = resolve_split_output_dir(input_path, output_dir);
    let token = guard.cancel_token();
    let mut throttler = ThrottledProgress::new(sink);
    let summary = split_file(
        input_path,
        resolved_output_dir,
        chunk_size_bytes,
        Some(&token),
        |event| throttler.on_event(&event),
    )
    .map_err(GuiError::from_core)?;

    Ok(SplitResult {
        bundle_path: summary.bundle_path,
        reused_chunks: summary.reused_chunks,
    })
}

fn execute_verify_with_core<F>(
    guard: &JobGuard,
    bundle_path: &Path,
    sink: &mut dyn ProgressSink,
    mut verify_core: F,
) -> Result<VerifyResult, GuiError>
where
    F: FnMut(
        &Path,
        Option<&Arc<AtomicBool>>,
        &mut dyn FnMut(ProgressEvent),
    ) -> Result<(), ChunkerError>,
{
    let token = guard.cancel_token();
    if token.load(Ordering::Acquire) {
        return Err(GuiError::cancelled());
    }

    match std::fs::metadata(bundle_path) {
        Ok(meta) => {
            if !meta.is_dir() {
                return Err(GuiError::from_core(ChunkerError::InvalidArgument(format!(
                    "Bundle path must be a directory: {}",
                    bundle_path.display()
                ))));
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(GuiError::from_core(ChunkerError::Io(e))),
    }

    let mut throttler = ThrottledProgress::new(sink);
    let mut on_progress = |event: ProgressEvent| throttler.on_event(&event);
    verify_core(bundle_path, Some(&token), &mut on_progress).map_err(GuiError::from_core)?;

    Ok(VerifyResult {
        bundle_path: bundle_path.to_path_buf(),
    })
}

pub fn execute_verify_with_guard(
    guard: &JobGuard,
    bundle_path: &Path,
    sink: &mut dyn ProgressSink,
) -> Result<VerifyResult, GuiError> {
    execute_verify_with_core(guard, bundle_path, sink, |bundle, token, on_progress| {
        verify_bundle(bundle, token, on_progress)
    })
}

pub fn execute_merge_with_guard(
    guard: &JobGuard,
    bundle_path: &Path,
    output_path: Option<&Path>,
    force: bool,
    sink: &mut dyn ProgressSink,
) -> Result<MergeResult, GuiError> {
    let token = guard.cancel_token();
    let mut throttler = ThrottledProgress::new(sink);
    let progress = |event| throttler.on_event(&event);
    let destination_path = if force {
        merge_confirmed_file(bundle_path, output_path, Some(&token), progress)
            .map_err(GuiError::from_core)?
    } else {
        merge_bundle(bundle_path, output_path, false, Some(&token), progress)
            .map_err(GuiError::from_merge_selection)?
    };

    Ok(MergeResult { destination_path })
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::fs::{self, File};
    use std::io::{Read, Write};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};

    use chunker_core::{OperationKind, ProgressEvent, verify_bundle};
    use serde_json;

    use super::{
        JobGuard, JobRunner, MergeResult, ProgressPayload, ProgressSink, ShutdownDecision,
        ShutdownTarget, SplitResult, ThrottledProgress, VecProgressSink, VerifyResult,
        execute_merge_with_guard, execute_split_with_guard, execute_verify_with_core,
        execute_verify_with_guard, resolve_split_output_dir,
    };

    const ONE_MIB: usize = 1024 * 1024;

    fn check_success_json(result: &impl serde::Serialize, expected: serde_json::Value) {
        let direct = serde_json::to_value(result);
        let wire = serde_json::to_string(result);
        assert!(
            direct.is_ok() && wire.is_ok(),
            "value: {direct:?}, wire: {wire:?}"
        );
        assert_eq!(direct.unwrap(), expected);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&wire.unwrap()).unwrap(),
            expected
        );
    }

    #[test]
    fn exact_success_paths_preserve_spelling_and_keys() {
        use serde_json::json;
        for text in ["a", " ./東京/résumé ", "parent-�/file"] {
            let path = PathBuf::from(text);
            for reused_chunks in [0, 3] {
                let split = SplitResult {
                    bundle_path: path.clone(),
                    reused_chunks,
                };
                check_success_json(
                    &split,
                    json!({"bundle_path": text, "reused_chunks": reused_chunks}),
                );
                assert_eq!(split.bundle_path.as_os_str(), text);
            }
            let verify = VerifyResult {
                bundle_path: path.clone(),
            };
            check_success_json(&verify, json!({"bundle_path": text}));
            assert_eq!(verify.bundle_path.as_os_str(), text);
            let merge = MergeResult {
                destination_path: path,
            };
            check_success_json(&merge, json!({"destination_path": text}));
            assert_eq!(merge.destination_path.as_os_str(), text);
        }
    }

    #[cfg(any(windows, unix))]
    fn non_text_path() -> PathBuf {
        #[cfg(windows)]
        let native = {
            use std::os::windows::ffi::OsStringExt;
            let units: Vec<_> = "parent-"
                .encode_utf16()
                .chain([0xd800])
                .chain("/file".encode_utf16())
                .collect();
            std::ffi::OsString::from_wide(&units)
        };
        #[cfg(unix)]
        let native = {
            use std::os::unix::ffi::OsStringExt;
            std::ffi::OsString::from_vec(b"parent-\xff/file".to_vec())
        };
        assert!(native.to_str().is_none());
        assert_ne!(native, "parent-�/file");
        native.into()
    }

    #[cfg(any(windows, unix))]
    #[test]
    fn split_non_text_success_preserves_reuse() {
        let path = non_text_path();
        for reused_chunks in [3, 0] {
            let result = SplitResult {
                bundle_path: path.clone(),
                reused_chunks,
            };
            check_success_json(
                &result,
                serde_json::json!({
                    "bundle_path": null, "display_path": "parent-�/file", "reused_chunks": reused_chunks
                }),
            );
            assert_eq!(result.bundle_path.as_os_str(), path.as_os_str());
        }
    }

    #[cfg(any(windows, unix))]
    #[test]
    fn verify_non_text_success_separates_display_path() {
        let path = non_text_path();
        let result = VerifyResult {
            bundle_path: path.clone(),
        };
        check_success_json(
            &result,
            serde_json::json!({"bundle_path": null, "display_path": "parent-�/file"}),
        );
        assert_eq!(result.bundle_path.as_os_str(), path.as_os_str());
    }

    #[cfg(any(windows, unix))]
    #[test]
    fn merge_non_text_success_separates_display_path() {
        let path = non_text_path();
        let result = MergeResult {
            destination_path: path.clone(),
        };
        check_success_json(
            &result,
            serde_json::json!({"destination_path": null, "display_path": "parent-�/file"}),
        );
        assert_eq!(result.destination_path.as_os_str(), path.as_os_str());
    }

    fn assert_send_sync_static<T: Send + Sync + 'static>() {}

    fn seeded_bytes(seed: u64, len: usize) -> Vec<u8> {
        let mut x = seed;
        let mut out = Vec::with_capacity(len);
        for _ in 0..len {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            out.push((x & 0xff) as u8);
        }
        out
    }

    fn write_fixture(path: &Path, bytes: &[u8]) {
        let mut f = File::create(path).expect("create fixture file");
        f.write_all(bytes).expect("write fixture bytes");
        f.sync_all().expect("sync fixture bytes");
    }

    fn read_fixture_bytes(path: &Path) -> Vec<u8> {
        let mut buf = Vec::new();
        File::open(path)
            .expect("open fixture file")
            .read_to_end(&mut buf)
            .expect("read fixture bytes");
        buf
    }

    #[test]
    fn runner_and_guard_types_are_send_sync_and_results_serialize() {
        assert_send_sync_static::<JobRunner>();
        assert_send_sync_static::<JobGuard>();

        assert_eq!(
            resolve_split_output_dir(Path::new("bare.bin"), None),
            Path::new(".")
        );
        assert_eq!(
            resolve_split_output_dir(Path::new("dir/file.bin"), None),
            Path::new("dir")
        );
        assert_eq!(
            resolve_split_output_dir(Path::new("dir/file.bin"), Some(Path::new("explicit"))),
            Path::new("explicit")
        );

        let split_json = serde_json::to_value(SplitResult {
            bundle_path: PathBuf::from("out/file.bin.chunks"),
            reused_chunks: 2,
        })
        .unwrap();
        assert_eq!(split_json["bundle_path"], "out/file.bin.chunks");
        assert_eq!(split_json["reused_chunks"], 2);

        let verify_json = serde_json::to_value(VerifyResult {
            bundle_path: PathBuf::from("out/file.bin.chunks"),
        })
        .unwrap();
        assert_eq!(verify_json["bundle_path"], "out/file.bin.chunks");

        let merge_json = serde_json::to_value(MergeResult {
            destination_path: PathBuf::from("out/file.bin"),
        })
        .unwrap();
        assert_eq!(merge_json["destination_path"], "out/file.bin");
    }

    #[test]
    fn round_trip_split_verify_merge_with_chunk_reuse() {
        let temp = tempfile::tempdir().unwrap();
        let src = temp.path().join("sample.bin");
        let payload = seeded_bytes(0xC0DE_1001, 2 * ONE_MIB + 4096);
        write_fixture(&src, &payload);

        let out_dir = temp.path().join("bundles");
        fs::create_dir_all(&out_dir).unwrap();

        let runner = JobRunner::new();
        let mut sink = VecProgressSink::default();

        // Split first time cleanly with 1 MiB chunks -> 3 chunks, 0 reused.
        let split1 = runner
            .execute_split(&src, Some(&out_dir), 1, &mut sink)
            .expect("initial split must succeed");
        assert_eq!(split1.bundle_path, out_dir.join("sample.bin.chunks"));
        assert_eq!(split1.reused_chunks, 0);

        // Corrupt chunk 2 only and delete manifest so next split reuses chunks 0 and 1.
        fs::remove_file(split1.bundle_path.join("manifest.json")).unwrap();
        write_fixture(&split1.bundle_path.join("part-0002.chk"), b"corrupt");

        sink.events.clear();
        let split2 = runner
            .execute_split(&src, Some(&out_dir), 1, &mut sink)
            .expect("resume split must succeed");
        assert_eq!(split2.bundle_path, out_dir.join("sample.bin.chunks"));
        assert_eq!(split2.reused_chunks, 2);

        sink.events.clear();
        let verify_res = runner
            .execute_verify(&split2.bundle_path, &mut sink)
            .expect("verify must succeed");
        assert_eq!(verify_res.bundle_path, split2.bundle_path);
        assert!(!sink.events.is_empty());

        sink.events.clear();
        let merge_res = runner
            .execute_merge(&split2.bundle_path, None, false, &mut sink)
            .expect("merge must succeed");
        let expected_dest = out_dir.join("sample.bin");
        assert_eq!(merge_res.destination_path, expected_dest);
        assert_eq!(read_fixture_bytes(&expected_dest), payload);
    }

    #[test]
    fn mutual_exclusion_and_guard_release_on_all_exit_paths() {
        let runner = JobRunner::new();

        // Active guard blocks second admission with JobInProgress and preserves active token.
        {
            let guard = runner.begin_job().expect("first job admitted");
            let token1 = guard.cancel_token();
            assert!(!token1.load(Ordering::Acquire));

            let err = runner
                .begin_job()
                .expect_err("second concurrent job must be refused");
            assert_eq!(err.code, "JobInProgress");
            assert_eq!(err.message, "Another operation is already in progress.");
            assert_eq!(err.path, None);
            assert!(!token1.load(Ordering::Acquire));
        }

        // After success via wrapper, a new job is admitted.
        let temp = tempfile::tempdir().unwrap();
        let empty = temp.path().join("empty.bin");
        write_fixture(&empty, &[]);
        let mut sink = VecProgressSink::default();
        runner
            .execute_split(&empty, Some(temp.path()), 1, &mut sink)
            .expect("admitted after guard drop");

        // After an ordinary error, a new job is admitted.
        let missing = temp.path().join("missing.bin");
        let err = runner
            .execute_split(&missing, Some(temp.path()), 1, &mut sink)
            .expect_err("missing input returns Io");
        assert_eq!(err.code, "Io");
        let g_after_err = runner.begin_job().expect("admitted after error");
        drop(g_after_err);

        // After cancellation, a new job is admitted with a fresh false token.
        let g_cancel = runner.begin_job().expect("admitted before cancel");
        let tok_cancel = g_cancel.cancel_token();
        runner.cancel();
        assert!(tok_cancel.load(Ordering::Acquire));
        drop(g_cancel);

        let g_next = runner.begin_job().expect("admitted after cancel drop");
        assert!(!g_next.cancel_token().load(Ordering::Acquire));
        drop(g_next);

        // After a caught panic while holding the guard, a new job is admitted cleanly.
        let runner_clone = runner.clone();
        let panic_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _held = runner_clone.begin_job().expect("admitted before panic");
            panic!("simulated worker panic");
        }));
        assert!(panic_res.is_err());

        let g_after_panic = runner
            .begin_job()
            .expect("guard release on unwind must allow later admission");
        drop(g_after_panic);
    }

    #[test]
    fn cancellation_and_shutdown_lifecycle_transitions() {
        let runner = JobRunner::new();

        // Idle cancel is a safe no-op.
        runner.cancel();

        // Cancel immediately after admission reaches the current job before worker entry.
        let temp = tempfile::tempdir().unwrap();
        let src = temp.path().join("precancel.bin");
        write_fixture(&src, b"hello");

        let guard = runner.begin_job().expect("admit job 1");
        let token1 = guard.cancel_token();
        runner.cancel();
        assert!(token1.load(Ordering::Acquire));

        let mut sink = VecProgressSink::default();
        let res = execute_split_with_guard(&guard, &src, Some(temp.path()), 1, &mut sink);
        let err = res.expect_err("cancelled before worker entry must fail");
        assert_eq!(err.code, "Cancelled");
        assert_eq!(err.message, "Operation cancelled.");
        drop(guard);

        // Late cancellation while idle cannot affect a later job.
        runner.cancel();
        let guard2 = runner.begin_job().expect("admit job 2");
        assert!(!guard2.cancel_token().load(Ordering::Acquire));
        drop(guard2);

        // Idle close and quit proceed immediately without setting close_on_finish.
        let idle_close_runner = JobRunner::new();
        assert_eq!(
            idle_close_runner.request_shutdown(ShutdownTarget::CloseWindow),
            ShutdownDecision::ProceedNow
        );
        assert!(!idle_close_runner.close_on_finish());
        assert_eq!(idle_close_runner.take_pending_shutdown(), None);

        let idle_exit_runner = JobRunner::new();
        assert_eq!(
            idle_exit_runner.request_shutdown(ShutdownTarget::ExitApp),
            ShutdownDecision::ProceedNow
        );
        assert!(!idle_exit_runner.close_on_finish());
        assert_eq!(idle_exit_runner.take_pending_shutdown(), None);

        // First active request defers shutdown, records target, sets close_on_finish, and cancels active job.
        let runner_active = JobRunner::new();
        {
            let active = runner_active
                .begin_job()
                .expect("admit active job for close test");
            let active_tok = active.cancel_token();

            assert_eq!(
                runner_active.request_shutdown(ShutdownTarget::ExitApp),
                ShutdownDecision::DeferAndCancel
            );
            assert!(runner_active.close_on_finish());
            assert!(active_tok.load(Ordering::Acquire));
            // Pending action is not exposed until after worker cleanup releases the guard.
            assert_eq!(runner_active.take_pending_shutdown(), None);

            // Admission stays blocked while closing.
            let blocked = runner_active
                .begin_job()
                .expect_err("admission must stay blocked while closing");
            assert_eq!(blocked.code, "Cancelled");
            assert_eq!(blocked.message, "Operation cancelled.");
            assert_eq!(blocked.path, None);
        }

        // Admission stays blocked even after cleanup while shutdown is pending.
        let blocked_after_cleanup = runner_active
            .begin_job()
            .expect_err("admission must stay blocked until final exit");
        assert_eq!(blocked_after_cleanup.code, "Cancelled");
        assert_eq!(blocked_after_cleanup.message, "Operation cancelled.");
        assert_eq!(blocked_after_cleanup.path, None);

        // Completion makes the pending action available exactly once.
        assert_eq!(
            runner_active.take_pending_shutdown(),
            Some(ShutdownTarget::ExitApp)
        );
        assert_eq!(runner_active.take_pending_shutdown(), None);
        assert!(!runner_active.close_on_finish());
        // Subsequent ExitRequested triggered by app.exit() proceeds immediately.
        assert_eq!(
            runner_active.request_shutdown(ShutdownTarget::ExitApp),
            ShutdownDecision::ProceedNow
        );
        let post_consume = runner_active
            .begin_job()
            .expect_err("admission must stay closed after completion");
        assert_eq!(post_consume.code, "Cancelled");
        assert_eq!(post_consume.message, "Operation cancelled.");
        assert_eq!(post_consume.path, None);

        // Second request before completion permits forced shutdown and clears pending action.
        let runner2 = JobRunner::new();
        let active2 = runner2.begin_job().expect("admit job for force close");
        assert_eq!(
            runner2.request_shutdown(ShutdownTarget::CloseWindow),
            ShutdownDecision::DeferAndCancel
        );
        assert_eq!(
            runner2.request_shutdown(ShutdownTarget::CloseWindow),
            ShutdownDecision::ProceedNow
        );
        drop(active2);
        assert_eq!(runner2.take_pending_shutdown(), None);
        let forced_err = runner2
            .begin_job()
            .expect_err("admission must stay closed after force close");
        assert_eq!(forced_err.code, "Cancelled");
        assert_eq!(forced_err.message, "Operation cancelled.");
        assert_eq!(forced_err.path, None);

        // Caught unwind with pending shutdown still exposes pending action once after unwind cleanup.
        let runner3 = JobRunner::new();
        let active3 = runner3.begin_job().expect("admit job for unwind close");
        assert_eq!(
            runner3.request_shutdown(ShutdownTarget::CloseWindow),
            ShutdownDecision::DeferAndCancel
        );
        let unwind_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _guard = active3;
            panic!("simulated unwind while shutting down");
        }));
        assert!(unwind_res.is_err());
        assert_eq!(
            runner3.take_pending_shutdown(),
            Some(ShutdownTarget::CloseWindow)
        );
        assert_eq!(runner3.take_pending_shutdown(), None);
    }

    #[test]
    fn throttled_progress_rules_with_fake_timestamps() {
        let base = Instant::now();
        let clock = RefCell::new(base);
        let mut sink = VecProgressSink::default();

        let make_event = |chunk: usize, bytes: u64, total_bytes: u64| ProgressEvent {
            operation: OperationKind::Split,
            current_chunk: chunk,
            total_chunks: 2,
            bytes_processed: bytes,
            total_bytes,
        };

        let mut throttler = ThrottledProgress::with_clock(&mut sink, || *clock.borrow());

        // 1. First event emits immediately at t0 = 0ms.
        throttler.on_event(&make_event(0, 100, 1000));

        // 2. Same chunk, 40ms elapsed (< 75ms), not final bytes -> suppressed; must NOT advance timestamp.
        *clock.borrow_mut() = base + Duration::from_millis(40);
        throttler.on_event(&make_event(0, 200, 1000));

        // 3. Same chunk, 75ms elapsed from t0 (only 35ms after suppressed event!) -> emits!
        *clock.borrow_mut() = base + Duration::from_millis(75);
        throttler.on_event(&make_event(0, 300, 1000));

        // 4. Chunk changes after only 10ms (< 75ms) -> emits immediately!
        *clock.borrow_mut() = base + Duration::from_millis(85);
        throttler.on_event(&make_event(1, 500, 1000));

        // 5. Same chunk (chunk 1), only 15ms later (< 75ms), final bytes == total_bytes -> emits!
        *clock.borrow_mut() = base + Duration::from_millis(100);
        throttler.on_event(&make_event(1, 1000, 1000));

        assert_eq!(
            sink.events,
            vec![
                ProgressPayload {
                    operation: super::GuiOperation::Split,
                    current_chunk: 0,
                    total_chunks: 2,
                    bytes_processed: 100,
                    total_bytes: 1000,
                },
                ProgressPayload {
                    operation: super::GuiOperation::Split,
                    current_chunk: 0,
                    total_chunks: 2,
                    bytes_processed: 300,
                    total_bytes: 1000,
                },
                ProgressPayload {
                    operation: super::GuiOperation::Split,
                    current_chunk: 1,
                    total_chunks: 2,
                    bytes_processed: 500,
                    total_bytes: 1000,
                },
                ProgressPayload {
                    operation: super::GuiOperation::Split,
                    current_chunk: 1,
                    total_chunks: 2,
                    bytes_processed: 1000,
                    total_bytes: 1000,
                },
            ]
        );

        // Zero chunks / zero bytes helper safety.
        let zero_payload = ProgressPayload {
            operation: super::GuiOperation::Verify,
            current_chunk: 0,
            total_chunks: 0,
            bytes_processed: 0,
            total_bytes: 0,
        };
        assert_eq!(zero_payload.display_chunk_one_based(), 0);
        let payload_json = serde_json::to_value(&zero_payload).unwrap();
        assert_eq!(payload_json["operation"], "Verify");
        assert_eq!(payload_json["total_chunks"], 0);
    }

    #[test]
    fn empty_bundle_round_trip_succeeds_without_progress_events() {
        let temp = tempfile::tempdir().unwrap();
        let src = temp.path().join("zero.bin");
        write_fixture(&src, &[]);

        let runner = JobRunner::new();
        let mut sink = VecProgressSink::default();

        let split_res = runner
            .execute_split(&src, None, 1, &mut sink)
            .expect("zero-byte split succeeds");
        assert_eq!(split_res.bundle_path, temp.path().join("zero.bin.chunks"));
        assert_eq!(split_res.reused_chunks, 0);

        sink.events.clear();
        let verify_res = runner
            .execute_verify(&split_res.bundle_path, &mut sink)
            .expect("zero-byte verify succeeds");
        assert_eq!(verify_res.bundle_path, split_res.bundle_path);
        assert!(sink.events.is_empty());

        let merged = temp.path().join("zero_restored.bin");
        let merge_res = runner
            .execute_merge(&split_res.bundle_path, Some(&merged), false, &mut sink)
            .expect("zero-byte merge succeeds");
        assert_eq!(merge_res.destination_path, merged);
        assert_eq!(read_fixture_bytes(&merged).len(), 0);
    }

    struct CancelAfterFirstProgressSink<'a> {
        runner: &'a JobRunner,
        bundle_dir: PathBuf,
        saw_first_tmp: bool,
        events: Vec<ProgressPayload>,
    }

    impl ProgressSink for CancelAfterFirstProgressSink<'_> {
        fn emit(&mut self, payload: ProgressPayload) {
            if !self.saw_first_tmp {
                assert!(
                    self.bundle_dir.join("part-0000.chk.tmp").exists(),
                    "owned chunk temp must exist during first progress callback"
                );
                self.saw_first_tmp = true;
                // Must not deadlock when sink calls back into runner.cancel().
                self.runner.cancel();
            }
            self.events.push(payload);
        }
    }

    #[test]
    fn live_temp_cancellation_inside_progress_callback_removes_tmp() {
        let temp = tempfile::tempdir().unwrap();
        let src = temp.path().join("large.bin");
        let payload = seeded_bytes(0xC0DE_2002, 2 * ONE_MIB + ONE_MIB / 2);
        write_fixture(&src, &payload);

        let runner = JobRunner::new();
        let bundle_dir = temp.path().join("large.bin.chunks");
        let mut sink = CancelAfterFirstProgressSink {
            runner: &runner,
            bundle_dir: bundle_dir.clone(),
            saw_first_tmp: false,
            events: Vec::new(),
        };

        let err = runner
            .execute_split(&src, None, 2, &mut sink)
            .expect_err("split cancelled from callback must fail with Cancelled");
        assert!(sink.saw_first_tmp, "progress callback must have run");
        assert_eq!(err.code, "Cancelled");
        assert_eq!(err.message, "Operation cancelled.");
        assert_eq!(err.path, None);
        assert!(
            !bundle_dir.join("part-0000.chk.tmp").exists(),
            "owned chunk temp must be removed on cancel cleanup"
        );
    }

    #[test]
    fn split_chunk_size_validation_and_verify_input_precedence() {
        let temp = tempfile::tempdir().unwrap();
        let runner = JobRunner::new();
        let mut sink = VecProgressSink::default();

        // Missing input proves MiB validation wins before opening the file.
        let missing = temp.path().join("does_not_exist.bin");
        let err_zero = runner
            .execute_split(&missing, None, 0, &mut sink)
            .expect_err("0 MiB must be refused");
        assert_eq!(err_zero.code, "InvalidArgument");
        assert_eq!(
            err_zero.message,
            "Invalid input: chunk size must be at least 1 MiB"
        );
        assert_eq!(err_zero.path, None);

        let overflow_mib = (u64::MAX / (ONE_MIB as u64)) + 1;
        let err_overflow = runner
            .execute_split(&missing, None, overflow_mib, &mut sink)
            .expect_err("overflow MiB must be refused");
        assert_eq!(err_overflow.code, "InvalidArgument");
        assert_eq!(
            err_overflow.message,
            "Invalid input: chunk size is too large"
        );
        assert_eq!(err_overflow.path, None);

        // 1 MiB exact split with omitted output_dir defaults to input parent.
        let one_mib_src = temp.path().join("one_mib.bin");
        write_fixture(&one_mib_src, &seeded_bytes(0xC0DE_3003, ONE_MIB));
        let split_ok = runner
            .execute_split(&one_mib_src, None, 1, &mut sink)
            .expect("1 MiB split must succeed");
        assert_eq!(split_ok.bundle_path, temp.path().join("one_mib.bin.chunks"));
        runner
            .execute_verify(&split_ok.bundle_path, &mut sink)
            .expect("verify on valid bundle dir must succeed");

        // Verify on an ordinary regular file fails with InvalidArgument.
        let ordinary_file = temp.path().join("ordinary.txt");
        write_fixture(&ordinary_file, b"not a dir");
        let verify_file_err = runner
            .execute_verify(&ordinary_file, &mut sink)
            .expect_err("verify on regular file must return InvalidArgument");
        assert_eq!(verify_file_err.code, "InvalidArgument");
        assert_eq!(
            verify_file_err.message,
            format!(
                "Invalid input: Bundle path must be a directory: {}",
                ordinary_file.display()
            )
        );
        assert_eq!(verify_file_err.path, None);

        // Verify on a missing path falls through to core and returns Io(NotFound) with exact OS message.
        let missing_bundle = temp.path().join("missing.chunks");
        let open_err = File::open(missing_bundle.join("manifest.json"))
            .expect_err("independent manifest open must fail");
        assert_eq!(open_err.kind(), std::io::ErrorKind::NotFound);
        let verify_missing_err = runner
            .execute_verify(&missing_bundle, &mut sink)
            .expect_err("missing bundle must map to Io");
        assert_eq!(verify_missing_err.code, "Io");
        assert_eq!(
            verify_missing_err.message,
            format!("File system error: {open_err}")
        );
        assert_eq!(verify_missing_err.path, None);

        // Pre-cancelled verify given an ordinary file returns Cancelled before metadata check.
        let guard = runner.begin_job().expect("admit pre-cancelled verify");
        runner.cancel();
        let precancel_err = execute_verify_with_guard(&guard, &ordinary_file, &mut sink)
            .expect_err("cancellation must precede directory check");
        assert_eq!(precancel_err.code, "Cancelled");
        assert_eq!(precancel_err.message, "Operation cancelled.");
        drop(guard);
    }

    #[test]
    fn confirmed_empty_directory_refuses_before_progress() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let src = root.join("data.bin");
        write_fixture(&src, b"NEW");
        let bundle = chunker_core::split_file(&src, root, ONE_MIB as u64, None, |_| {})
            .unwrap()
            .bundle_path;
        let out = root.join("empty");
        fs::create_dir(&out).unwrap();
        let mut sink = VecProgressSink::default();
        let error = JobRunner::new()
            .execute_merge(&bundle, Some(&out), true, &mut sink)
            .unwrap_err();
        assert_eq!(error.code, "Io");
        assert_eq!(
            error.message,
            format!(
                "File system error: Merge destination is a directory: {}. Choose another output file or folder.",
                out.display()
            )
        );
        assert_eq!(error.path, None);
        assert!(sink.events.is_empty());
        assert_eq!(fs::read_dir(out).unwrap().count(), 0);
        assert_eq!(read_fixture_bytes(&src), b"NEW");
    }

    #[test]
    fn invalid_confirmation_keeps_earlier_errors() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let runner = JobRunner::new();
        let mut sink = VecProgressSink::default();
        let missing = root.join("missing");
        let guard = runner.begin_job().unwrap();
        runner.cancel();
        let err = execute_merge_with_guard(&guard, &missing, None, true, &mut sink).unwrap_err();
        assert_eq!(
            (err.code.as_str(), err.message.as_str(), err.path),
            ("Cancelled", "Operation cancelled.", None)
        );
        drop(guard);
        let open_err = File::open(missing.join("manifest.json")).unwrap_err();
        let err = runner
            .execute_merge(&missing, None, true, &mut sink)
            .unwrap_err();
        assert_eq!(err.code, "Io");
        assert_eq!(err.message, format!("File system error: {open_err}"));
        assert_eq!(err.path, None);
        let manifest = root.join("manifest.json");
        write_fixture(&manifest, b"{");
        let err = runner
            .execute_merge(&manifest, None, true, &mut sink)
            .unwrap_err();
        assert_eq!(err.code, "InvalidArgument");
        assert_eq!(
            err.message,
            format!(
                "Invalid input: Bundle path must be a directory: {}",
                manifest.display()
            )
        );
        assert_eq!(err.path, None);
        let err = runner
            .execute_merge(root, None, true, &mut sink)
            .unwrap_err();
        assert_eq!(err.code, "Manifest");
        assert_eq!(
            err.message,
            "Could not read manifest.json: EOF while parsing an object at line 1 column 1"
        );
        assert_eq!(err.path, None);
        assert!(sink.events.is_empty());
        assert_eq!(read_fixture_bytes(&manifest), b"{");
    }

    #[test]
    fn relative_consent_preserves_inherited_working_directory() {
        use std::process::{Command, Stdio};

        const TEST: &str = "runner::tests::relative_consent_and_direct_retries";
        for setting in [None, Some("0"), Some("1")] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path();
            write_fixture(&root.join("data.bin"), b"KEEP");
            write_fixture(&root.join("late.bin"), b"SAFE");
            let listing = || {
                let mut names = fs::read_dir(root)
                    .unwrap()
                    .map(|entry| entry.unwrap().file_name())
                    .collect::<Vec<_>>();
                names.sort();
                names
            };
            let before = listing();
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .args(["--exact", TEST, "--nocapture"])
                .current_dir(root)
                .env_remove("CHUNKER_CONSENT_CWD")
                .stdout(Stdio::piped());
            if let Some(value) = setting {
                command.env("CHUNKER_CONSENT_CWD", value);
            }
            let mut child = command.spawn().unwrap();
            let deadline = Instant::now() + Duration::from_secs(30);
            while child.try_wait().unwrap().is_none() {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    child.wait().unwrap();
                    panic!("{TEST} timed out with setting {setting:?}");
                }
                std::thread::yield_now();
            }
            let result = child.wait_with_output().unwrap();
            assert_eq!(
                read_fixture_bytes(&root.join("data.bin")),
                b"KEEP",
                "{setting:?}"
            );
            assert_eq!(
                read_fixture_bytes(&root.join("late.bin")),
                b"SAFE",
                "{setting:?}"
            );
            assert_eq!(listing(), before, "{setting:?}");
            let stdout = String::from_utf8(result.stdout).unwrap();
            assert!(result.status.success(), "{setting:?}: {stdout}");
            assert!(stdout.contains(&format!("test {TEST} ... ok")), "{stdout}");
            assert!(
                stdout.contains("test result: ok. 1 passed; 0 failed; 0 ignored;"),
                "{stdout}"
            );
        }
    }

    #[test]
    fn relative_consent_and_direct_retries() {
        // Keep the input paths relative without taking ownership of the working directory.
        let cwd = std::env::current_dir().unwrap();
        let temp = tempfile::tempdir_in(&cwd).unwrap();
        let root = temp.path();
        let relative_root = root.strip_prefix(&cwd).unwrap();
        let src = root.join("data.bin");
        write_fixture(&src, b"NEW");
        let out = relative_root.join("out");
        fs::create_dir(&out).unwrap();
        let bundle = chunker_core::split_file(&src, &out, ONE_MIB as u64, None, |_| {})
            .unwrap()
            .bundle_path;
        assert!(bundle.is_relative());
        let dest = root.join("out").join("data.bin");
        let runner = JobRunner::new();
        let mut sink = VecProgressSink::default();
        for selected in [None, Some(out.as_path())] {
            write_fixture(&dest, b"OLD");
            let err = runner
                .execute_merge(&bundle, selected, false, &mut sink)
                .unwrap_err();
            assert_eq!(err.code, "DestinationAlreadyExists");
            assert_eq!(
                err.message,
                format!("File already exists: {}", dest.display())
            );
            assert_eq!(err.path.as_deref(), dest.to_str());
            assert_eq!(read_fixture_bytes(&dest), b"OLD");
            assert!(sink.events.is_empty());
            let result = runner
                .execute_merge(&bundle, err.path.as_deref().map(Path::new), true, &mut sink)
                .unwrap();
            assert_eq!(result.destination_path.as_os_str(), dest.as_os_str());
            assert_eq!(read_fixture_bytes(&dest), b"NEW");
            assert_eq!(sink.events.len(), 1);
            sink.events.clear();
        }
        let relative = out.join("data.bin");
        for input in [None, Some(Path::new("")), Some(&relative)] {
            let error = runner
                .execute_merge(&bundle, input, true, &mut sink)
                .unwrap_err();
            let message = if input == Some(&relative) {
                format!(
                    "Invalid input: Confirmed Merge requires an absolute file path with a filename: {}",
                    relative.display()
                )
            } else {
                "Invalid input: Confirmed Merge requires a non-empty file path.".to_owned()
            };
            assert_eq!(error.code, "InvalidArgument");
            assert_eq!(error.message, message);
            assert_eq!(error.path, None);
            assert!(sink.events.is_empty());
        }
        assert_eq!(read_fixture_bytes(&dest), b"NEW");
        assert_eq!(fs::read_dir(out).unwrap().count(), 2);

        // A file appearing after the payload still needs an absolute prompt.
        struct OccupyOnProgress<'a> {
            path: &'a Path,
            calls: usize,
        }
        impl ProgressSink for OccupyOnProgress<'_> {
            fn emit(&mut self, event: ProgressPayload) {
                assert_eq!(event.bytes_processed, 3);
                self.calls += 1;
                write_fixture(self.path, b"KEEP");
            }
        }
        let late = root.join("late.bin");
        let mut occupy = OccupyOnProgress {
            path: &late,
            calls: 0,
        };
        let relative_late = relative_root.join("late.bin");
        let err = runner
            .execute_merge(&bundle, Some(&relative_late), false, &mut occupy)
            .unwrap_err();
        assert_eq!(occupy.calls, 1);
        assert_eq!(err.code, "DestinationAlreadyExists");
        assert_eq!(
            err.message,
            format!("File already exists: {}", late.display())
        );
        assert_eq!(err.path.as_deref(), late.to_str());
        assert_eq!(read_fixture_bytes(&late), b"KEEP");
        assert!(!root.join("late.bin.tmp").exists());
    }

    #[cfg(windows)]
    #[test]
    fn ordinary_alias_collision_cannot_prompt() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let src = root.join("data.bin");
        write_fixture(&src, b"NEW");
        let bundle = chunker_core::split_file(&src, root, ONE_MIB as u64, None, |_| {})
            .unwrap()
            .bundle_path;
        write_fixture(&src, b"KEEP");
        let runner = JobRunner::new();
        let mut sink = VecProgressSink::default();
        for spelling in ["data.bin.", "data.bin "] {
            let path = root.join(spelling);
            assert_eq!(read_fixture_bytes(&path), b"KEEP");
            let err = runner
                .execute_merge(&bundle, Some(&path), false, &mut sink)
                .unwrap_err();
            assert_eq!(err.code, "DestinationAlreadyExists");
            assert_eq!(
                err.message,
                format!("File already exists: {}", path.display())
            );
            assert_eq!(err.path, None);
            let err = runner
                .execute_merge(&bundle, Some(&path), true, &mut sink)
                .unwrap_err();
            assert_eq!(err.code, "InvalidArgument");
            assert_eq!(
                err.message,
                format!(
                    "Invalid input: Cannot confirm overwrite for a Windows device, stream, or trailing dot/space path: {}",
                    path.display()
                )
            );
            assert_eq!(err.path, None);
            assert_eq!(read_fixture_bytes(&src), b"KEEP");
            assert!(sink.events.is_empty());
        }
    }

    #[test]
    fn merge_overwrite_refusal_and_explicit_force_retry() {
        let temp = tempfile::tempdir().unwrap();
        let src = temp.path().join("target.bin");
        let original = seeded_bytes(0xC0DE_4004, ONE_MIB + 512);
        write_fixture(&src, &original);

        let bundle_parent = temp.path().join("bundle_parent");
        fs::create_dir_all(&bundle_parent).unwrap();

        let runner = JobRunner::new();
        let mut sink = VecProgressSink::default();
        let split_res = runner
            .execute_split(&src, Some(&bundle_parent), 1, &mut sink)
            .expect("split succeeds");

        // Existing default destination beside bundle.
        let existing_dest = bundle_parent.join("target.bin");
        let sentinel = b"existing sentinel bytes";
        write_fixture(&existing_dest, sentinel);

        let err = runner
            .execute_merge(&split_res.bundle_path, None, false, &mut sink)
            .expect_err("merge without force must refuse existing destination");
        assert_eq!(err.code, "DestinationAlreadyExists");
        assert_eq!(
            err.message,
            format!("File already exists: {}", existing_dest.display())
        );
        let returned_path = err
            .path
            .as_ref()
            .expect("UTF-8 resolved destination must populate path");
        assert_eq!(PathBuf::from(returned_path), existing_dest);
        assert_eq!(read_fixture_bytes(&existing_dest), sentinel);

        // Retry with force = true and the exact returned path via guard helper too.
        let guard = runner.begin_job().expect("admit forced retry");
        let merge_res = execute_merge_with_guard(
            &guard,
            &split_res.bundle_path,
            Some(&PathBuf::from(returned_path)),
            true,
            &mut sink,
        )
        .expect("forced retry must succeed");
        drop(guard);
        assert_eq!(merge_res.destination_path, existing_dest);
        assert_eq!(read_fixture_bytes(&existing_dest), original);
    }

    fn assert_admission_refused_during_shutdown(runner: &JobRunner) {
        let err = runner
            .begin_job()
            .expect_err("admission must be refused while shutdown is pending/consumed");
        assert_eq!(err.code, "Cancelled");
        assert_eq!(err.message, "Operation cancelled.");
        assert_eq!(err.path, None);
    }

    #[test]
    fn idle_close_window_closes_admission_without_queueing() {
        let runner = JobRunner::new();
        assert_eq!(
            runner.request_shutdown(ShutdownTarget::CloseWindow),
            ShutdownDecision::ProceedNow
        );
        assert_eq!(runner.take_pending_shutdown(), None);
        assert!(!runner.close_on_finish());
        assert_admission_refused_during_shutdown(&runner);
    }

    #[test]
    fn idle_exit_app_closes_admission_without_queueing() {
        let runner = JobRunner::new();
        assert_eq!(
            runner.request_shutdown(ShutdownTarget::ExitApp),
            ShutdownDecision::ProceedNow
        );
        assert_eq!(runner.take_pending_shutdown(), None);
        assert!(!runner.close_on_finish());
        assert_admission_refused_during_shutdown(&runner);
    }

    fn setup_ready_shutdown_after_cleanup(first: ShutdownTarget) -> JobRunner {
        let runner = JobRunner::new();
        let guard = runner.begin_job().expect("admit active job");
        let token = guard.cancel_token();
        assert_eq!(
            runner.request_shutdown(first),
            ShutdownDecision::DeferAndCancel
        );
        assert!(token.load(Ordering::Acquire));
        assert_eq!(runner.take_pending_shutdown(), None);
        drop(guard);
        runner
    }

    #[test]
    fn ready_close_followed_by_close_retires_queued_action() {
        let runner = setup_ready_shutdown_after_cleanup(ShutdownTarget::CloseWindow);
        assert_eq!(
            runner.request_shutdown(ShutdownTarget::CloseWindow),
            ShutdownDecision::ProceedNow
        );
        assert_admission_refused_during_shutdown(&runner);
        assert!(!runner.close_on_finish());
        assert_eq!(runner.take_pending_shutdown(), None);
    }

    #[test]
    fn ready_close_followed_by_exit_retires_queued_action() {
        let runner = setup_ready_shutdown_after_cleanup(ShutdownTarget::CloseWindow);
        assert_eq!(
            runner.request_shutdown(ShutdownTarget::ExitApp),
            ShutdownDecision::ProceedNow
        );
        assert_admission_refused_during_shutdown(&runner);
        assert!(!runner.close_on_finish());
        assert_eq!(runner.take_pending_shutdown(), None);
    }

    #[test]
    fn ready_exit_followed_by_exit_retires_queued_action() {
        let runner = setup_ready_shutdown_after_cleanup(ShutdownTarget::ExitApp);
        assert_eq!(
            runner.request_shutdown(ShutdownTarget::ExitApp),
            ShutdownDecision::ProceedNow
        );
        assert_admission_refused_during_shutdown(&runner);
        assert!(!runner.close_on_finish());
        assert_eq!(runner.take_pending_shutdown(), None);
    }

    #[test]
    fn ready_exit_followed_by_close_preserves_exit_for_one_take() {
        let runner = setup_ready_shutdown_after_cleanup(ShutdownTarget::ExitApp);
        assert_eq!(
            runner.request_shutdown(ShutdownTarget::CloseWindow),
            ShutdownDecision::ProceedNow
        );
        assert_admission_refused_during_shutdown(&runner);
        assert!(runner.close_on_finish());
        assert_eq!(
            runner.take_pending_shutdown(),
            Some(ShutdownTarget::ExitApp)
        );
        assert_eq!(runner.take_pending_shutdown(), None);
        assert!(!runner.close_on_finish());
        assert_admission_refused_during_shutdown(&runner);
    }

    #[test]
    fn verify_core_call_counts_and_precedence() {
        let temp = tempfile::tempdir().unwrap();
        let runner = JobRunner::new();
        let mut sink = VecProgressSink::default();

        // 1. Missing bundle path calls core exactly once and preserves NotFound diagnostic.
        let missing = temp.path().join("missing_for_count.chunks");
        let open_err = File::open(missing.join("manifest.json"))
            .expect_err("independent manifest open must fail");
        assert_eq!(open_err.kind(), std::io::ErrorKind::NotFound);

        let mut missing_calls = 0usize;
        let guard1 = runner.begin_job().expect("admit missing verify");
        let missing_err =
            execute_verify_with_core(&guard1, &missing, &mut sink, |bundle, token, cb| {
                missing_calls += 1;
                verify_bundle(bundle, token, cb)
            })
            .expect_err("missing bundle must fail with Io");
        drop(guard1);
        assert_eq!(
            missing_calls, 1,
            "missing bundle path must call core verify_bundle once"
        );
        assert_eq!(missing_err.code, "Io");
        assert_eq!(
            missing_err.message,
            format!("File system error: {open_err}")
        );
        assert_eq!(missing_err.path, None);

        // 2. Ordinary regular file refuses before core (0 calls into core).
        let ordinary_file = temp.path().join("ordinary_for_count.bin");
        write_fixture(&ordinary_file, b"regular file");
        let mut file_calls = 0usize;
        let guard2 = runner.begin_job().expect("admit file verify");
        let file_err =
            execute_verify_with_core(&guard2, &ordinary_file, &mut sink, |bundle, token, cb| {
                file_calls += 1;
                verify_bundle(bundle, token, cb)
            })
            .expect_err("ordinary file must fail with InvalidArgument");
        drop(guard2);
        assert_eq!(
            file_calls, 0,
            "ordinary file must make zero calls into core"
        );
        assert_eq!(file_err.code, "InvalidArgument");
        assert_eq!(
            file_err.message,
            format!(
                "Invalid input: Bundle path must be a directory: {}",
                ordinary_file.display()
            )
        );
        assert_eq!(file_err.path, None);

        // 3. Pre-cancelled job given a regular file returns Cancelled before metadata/core (0 calls).
        let mut cancel_calls = 0usize;
        let guard3 = runner.begin_job().expect("admit pre-cancelled verify");
        runner.cancel();
        let cancel_err =
            execute_verify_with_core(&guard3, &ordinary_file, &mut sink, |bundle, token, cb| {
                cancel_calls += 1;
                verify_bundle(bundle, token, cb)
            })
            .expect_err("pre-cancelled verify must return Cancelled");
        drop(guard3);
        assert_eq!(
            cancel_calls, 0,
            "pre-cancelled verify must make zero calls into core"
        );
        assert_eq!(cancel_err.code, "Cancelled");
        assert_eq!(cancel_err.message, "Operation cancelled.");
        assert_eq!(cancel_err.path, None);
    }
}
