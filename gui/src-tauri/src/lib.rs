use std::path::PathBuf;

use tauri::{Emitter, Manager};

use error::GuiError;
use runner::{
    JobGuard, JobRunner, MergeResult, ProgressPayload, ProgressSink, ShutdownDecision,
    ShutdownTarget, SplitResult, VerifyResult, execute_merge_with_guard, execute_split_with_guard,
    execute_verify_with_guard,
};

pub mod error;
pub mod runner;

struct ChannelProgressSink<F> {
    send: F,
}

impl<F> ChannelProgressSink<F> {
    fn new(send: F) -> Self {
        Self { send }
    }
}

impl<F, E> ProgressSink for ChannelProgressSink<F>
where
    F: FnMut(ProgressPayload) -> Result<(), E>,
{
    fn emit(&mut self, payload: ProgressPayload) {
        // Ignore IPC send errors (for example, a closed webview) so the core
        // operation and JobGuard cleanup still complete without panicking.
        let _ = (self.send)(payload);
    }
}

struct WorkerScope<F: FnOnce()> {
    guard: Option<JobGuard>,
    on_after_drop: Option<F>,
}

impl<F: FnOnce()> Drop for WorkerScope<F> {
    fn drop(&mut self) {
        // Release the job guard (and advance Pending -> Ready) before scheduling
        // shutdown delivery on the main thread.
        drop(self.guard.take());
        if let Some(schedule) = self.on_after_drop.take() {
            schedule();
        }
    }
}

fn deliver_pending_shutdown<D, E>(runner: &JobRunner, mut destroy_window: D, mut exit_app: E)
where
    D: FnMut(),
    E: FnMut(),
{
    match runner.take_pending_shutdown() {
        Some(ShutdownTarget::CloseWindow) => destroy_window(),
        Some(ShutdownTarget::ExitApp) => exit_app(),
        None => {}
    }
}

fn run_worker_with_completion<T, W, S, D, E>(
    guard: JobGuard,
    runner: JobRunner,
    work: W,
    schedule_main: S,
    mut destroy_window: D,
    mut exit_app: E,
) -> Result<T, GuiError>
where
    W: FnOnce(&JobGuard) -> Result<T, GuiError>,
    S: FnOnce(Box<dyn FnOnce() + Send>),
    D: FnMut() + Send + 'static,
    E: FnMut() + Send + 'static,
{
    let scope = WorkerScope {
        guard: Some(guard),
        on_after_drop: Some(move || {
            schedule_main(Box::new(move || {
                deliver_pending_shutdown(&runner, &mut destroy_window, &mut exit_app);
            }));
        }),
    };
    let guard_ref = scope
        .guard
        .as_ref()
        .expect("JobGuard must stay armed while worker runs");
    work(guard_ref)
}

fn apply_shutdown_event<P, E>(
    runner: &JobRunner,
    target: ShutdownTarget,
    prevent: P,
    emit_cancelling: E,
) -> ShutdownDecision
where
    P: FnOnce(),
    E: FnOnce(),
{
    let decision = runner.request_shutdown(target);
    if decision == ShutdownDecision::DeferAndCancel {
        prevent();
        emit_cancelling();
    }
    decision
}

async fn dispatch_job<R: tauri::Runtime, T, W>(
    app: tauri::AppHandle<R>,
    runner: &JobRunner,
    work: W,
) -> Result<T, GuiError>
where
    T: Send + 'static,
    W: FnOnce(&JobGuard) -> Result<T, GuiError> + Send + 'static,
{
    let guard = runner.begin_job()?;
    let runner_for_worker = runner.clone();
    let app_for_schedule = app.clone();
    let app_for_window = app.clone();
    let app_for_exit = app;

    let join_res = tauri::async_runtime::spawn_blocking(move || {
        run_worker_with_completion(
            guard,
            runner_for_worker,
            work,
            move |cb| {
                // If the event loop has already stopped, ignore scheduling failure
                // without panicking during cleanup.
                let _ = app_for_schedule.run_on_main_thread(cb);
            },
            move || {
                if let Some(window) = app_for_window.get_webview_window("main") {
                    let _ = window.destroy();
                }
            },
            move || {
                app_for_exit.exit(0);
            },
        )
    })
    .await;

    match join_res {
        Ok(res) => res,
        Err(_) => Err(GuiError::worker_failed()),
    }
}

#[tauri::command]
async fn run_split<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: tauri::State<'_, JobRunner>,
    input_path: PathBuf,
    output_dir: Option<PathBuf>,
    chunk_size_mib: u64,
    on_progress: tauri::ipc::Channel<ProgressPayload>,
) -> Result<SplitResult, GuiError> {
    dispatch_job(app, &state, move |guard| {
        let mut sink = ChannelProgressSink::new(move |payload| on_progress.send(payload));
        execute_split_with_guard(
            guard,
            &input_path,
            output_dir.as_deref(),
            chunk_size_mib,
            &mut sink,
        )
    })
    .await
}

#[tauri::command]
async fn run_verify(
    app: tauri::AppHandle,
    state: tauri::State<'_, JobRunner>,
    bundle_path: PathBuf,
    on_progress: tauri::ipc::Channel<ProgressPayload>,
) -> Result<VerifyResult, GuiError> {
    dispatch_job(app, &state, move |guard| {
        let mut sink = ChannelProgressSink::new(move |payload| on_progress.send(payload));
        execute_verify_with_guard(guard, &bundle_path, &mut sink)
    })
    .await
}

#[tauri::command]
async fn run_merge<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: tauri::State<'_, JobRunner>,
    bundle_path: PathBuf,
    output_path: Option<PathBuf>,
    force: bool,
    on_progress: tauri::ipc::Channel<ProgressPayload>,
) -> Result<MergeResult, GuiError> {
    dispatch_job(app, &state, move |guard| {
        let mut sink = ChannelProgressSink::new(move |payload| on_progress.send(payload));
        execute_merge_with_guard(
            guard,
            &bundle_path,
            output_path.as_deref(),
            force,
            &mut sink,
        )
    })
    .await
}

#[tauri::command]
fn cancel_operation(state: tauri::State<'_, JobRunner>) -> Result<(), GuiError> {
    state.cancel();
    Ok(())
}

#[cfg(target_os = "windows")]
fn set_windows_large_icon(window: &tauri::WebviewWindow) {
    use std::{ffi::c_void, ptr};
    use tauri::utils::platform::WINDOWS_APP_ICON_RESOURCE_ID;

    const IMAGE_ICON: u32 = 1;
    const LR_DEFAULTSIZE: u32 = 0x0040;
    const LR_SHARED: u32 = 0x8000;
    const WM_SETICON: u32 = 0x0080;
    const ICON_BIG: usize = 1;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleHandleW(name: *const u16) -> *mut c_void;
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn LoadImageW(
            module: *mut c_void,
            name: *const u16,
            image_type: u32,
            width: i32,
            height: i32,
            flags: u32,
        ) -> *mut c_void;
        fn SendMessageW(window: *mut c_void, message: u32, wparam: usize, lparam: isize) -> isize;
    }

    let Ok(hwnd) = window.hwnd() else {
        return;
    };

    // SAFETY: A null name selects this process's executable. The icon ordinal
    // is encoded as a Win32 resource pointer. LR_SHARED keeps the icon valid
    // for the lifetime of the executable, and setup runs on the window's thread.
    unsafe {
        let module = GetModuleHandleW(ptr::null());
        if module.is_null() {
            return;
        }
        let icon = LoadImageW(
            module,
            ptr::without_provenance(WINDOWS_APP_ICON_RESOURCE_ID as usize),
            IMAGE_ICON,
            0,
            0,
            LR_DEFAULTSIZE | LR_SHARED,
        );
        if !icon.is_null() {
            SendMessageW(hwnd.0, WM_SETICON, ICON_BIG, icon.addr() as isize);
        }
    }
}

pub fn run() {
    let builder = tauri::Builder::default();
    #[cfg(target_os = "windows")]
    let builder = builder.setup(|app| {
        if let Some(window) = app.get_webview_window("main") {
            set_windows_large_icon(&window);
        }
        Ok(())
    });
    let app = builder
        .manage(JobRunner::new())
        .plugin(tauri_plugin_dialog::init())
        .invoke_handler(tauri::generate_handler![
            run_split,
            run_verify,
            run_merge,
            cancel_operation
        ])
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event
                && window.label() == "main"
            {
                let runner = window.state::<JobRunner>();
                apply_shutdown_event(
                    &runner,
                    ShutdownTarget::CloseWindow,
                    || api.prevent_close(),
                    || {
                        let _ = window.app_handle().emit("cancelling-on-close", ());
                    },
                );
            }
        })
        .build(tauri::generate_context!())
        .expect("error while building Chunker");

    app.run(|app_handle, event| {
        if let tauri::RunEvent::ExitRequested { api, .. } = event {
            let runner = app_handle.state::<JobRunner>();
            apply_shutdown_event(
                &runner,
                ShutdownTarget::ExitApp,
                || api.prevent_exit(),
                || {
                    let _ = app_handle.emit("cancelling-on-close", ());
                },
            );
        }
    });
}

#[cfg(test)]
mod merge_command {
    use super::*;
    use serde_json::{Value, json};
    use std::sync::{Arc, Mutex, mpsc};
    use std::time::Duration;
    use tauri::ipc::{CallbackFn, InvokeResponse, InvokeResponseBody};
    use tauri::test::{INVOKE_KEY, mock_builder, mock_context, noop_assets};

    pub(super) fn session() -> impl Fn(Value) -> (Result<Value, Value>, Vec<Value>) {
        command_session("run_merge")
    }

    pub(super) fn command_session(
        cmd: &'static str,
    ) -> impl Fn(Value) -> (Result<Value, Value>, Vec<Value>) {
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = events.clone();
        let app = mock_builder()
            .manage(JobRunner::new())
            .invoke_handler(tauri::generate_handler![run_merge, run_split])
            .channel_interceptor(move |_, channel, index, body| {
                let InvokeResponseBody::Json(text) = body else {
                    panic!("expected JSON progress");
                };
                let event: Value = serde_json::from_str(text).unwrap();
                sink.lock().unwrap().push(json!([channel.0, index, event]));
                true
            })
            .build(mock_context(noop_assets()))
            .unwrap();
        let window = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .unwrap();
        move |body| {
            let _keep_alive = &app;
            let (tx, rx) = mpsc::sync_channel(1);
            let url = if cfg!(windows) {
                "http://tauri.localhost"
            } else {
                "tauri://localhost"
            };
            window.clone().on_message(
                tauri::webview::InvokeRequest {
                    cmd: cmd.into(),
                    callback: CallbackFn(10),
                    error: CallbackFn(11),
                    url: url.parse().unwrap(),
                    body: body.into(),
                    headers: Default::default(),
                    invoke_key: INVOKE_KEY.into(),
                },
                Box::new(move |_, _, response, _, _| tx.send(response).unwrap()),
            );
            let response = match rx.recv_timeout(Duration::from_secs(10)).unwrap() {
                InvokeResponse::Ok(body) => Ok(body.deserialize().unwrap()),
                InvokeResponse::Err(error) => Err(error.0),
            };
            (response, std::mem::take(&mut *events.lock().unwrap()))
        }
    }

    #[test]
    fn split_source_protection_releases_job_after_refusal() {
        use std::fs;
        use std::io::Read;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let bundle = root.join("manifest.json.tmp.chunks");
        let input = bundle.join("manifest.json.tmp");
        let blocker = bundle.join("part-0000.chk.tmp");
        fs::create_dir_all(&blocker).unwrap();
        fs::write(&input, b"data").unwrap();
        let send = command_session("run_split");
        let split = |output: &std::path::Path| {
            send(json!({
                "inputPath": input, "outputDir": output, "chunkSizeMib": 1,
                "onProgress": "__CHANNEL__:7"
            }))
        };
        let (response, events) = split(root);
        assert!(events.is_empty(), "{events:?}");
        assert_eq!(
            response,
            Err(json!({
                "code": "InvalidArgument", "path": null,
                "message": "Invalid input: Split input is also a file managed by the output bundle. Choose a different output folder."
            }))
        );
        assert!(blocker.is_dir());
        assert_eq!(fs::read_dir(&bundle).unwrap().count(), 2);
        let safe = root.join("safe");
        let (response, events) = split(&safe);
        let created = safe.join("manifest.json.tmp.chunks");
        assert_eq!(
            response,
            Ok(json!({"bundle_path": created, "reused_chunks": 0}))
        );
        assert_eq!(
            events,
            [json!([7, 0, {"operation":"Split","current_chunk":0,
                "total_chunks":1,"bytes_processed":4,"total_bytes":4}])]
        );
        chunker_core::verify_bundle(&created, None, |_| {}).unwrap();
        let restored = root.join("restored.bin");
        chunker_core::merge_bundle(&created, Some(&restored), false, None, |_| {}).unwrap();
        for path in [input, restored] {
            let mut data = Vec::new();
            fs::File::open(path)
                .unwrap()
                .take(5)
                .read_to_end(&mut data)
                .unwrap();
            assert_eq!(data, b"data");
        }
    }

    #[cfg(any(windows, unix))]
    #[test]
    fn non_text_parent_default_merge_and_controls() {
        non_text::run();
    }

    #[cfg(any(windows, unix))]
    mod non_text {
        use super::{Duration, json, session};
        use std::fs::{self, File};
        use std::io::{Read, Seek, Write};
        use std::path::Path;
        use std::process::{Child, Command};
        use std::time::Instant;
        use std::{env, io};

        const TEST: &str = "merge_command::non_text_parent_default_merge_and_controls";
        const KEY: &str = "CHUNKER_MERGE_NATIVE_ROOT";

        struct ChildGuard(Child);

        impl Drop for ChildGuard {
            fn drop(&mut self) {
                if !matches!(self.0.try_wait(), Ok(Some(_))) {
                    let _ = self.0.kill();
                    let _ = self.0.wait();
                }
            }
        }

        fn diagnostics(mut file: File) -> String {
            file.rewind().unwrap();
            let mut bytes = Vec::new();
            file.take(32768).read_to_end(&mut bytes).unwrap();
            String::from_utf8_lossy(&bytes).into_owned()
        }

        fn entries(path: &Path) -> usize {
            fs::read_dir(path).unwrap().fold(0, |count, entry| {
                entry.unwrap();
                count + 1
            })
        }

        pub(super) fn run() {
            let start = Instant::now();
            let args: Vec<_> = env::args_os().skip(1).collect();
            let temp = env::temp_dir().canonicalize().unwrap();
            let cwd = env::current_dir().unwrap();
            // Only the reserved argument sequence can enter the fixture, never the key alone.
            let reserved_token = args.iter().any(|arg| {
                let bytes = arg.as_encoded_bytes();
                bytes
                    .strip_prefix(b"--skip=")
                    .unwrap_or(bytes)
                    .starts_with(b"a3-03-")
            });
            if reserved_token
                || (args.iter().any(|a| a == "--skip") && args.iter().any(|a| a == TEST))
            {
                let root = cwd.canonicalize().unwrap();
                let token = root.file_name().unwrap().to_str().unwrap();
                assert!(token.is_ascii() && token.starts_with("a3-03-") && token.len() > 6);
                assert!(!TEST.contains(token));
                assert_eq!(args, ["--exact", TEST, "--skip", token]);
                assert_eq!(env::var_os(KEY).unwrap(), root.as_os_str());
                assert_eq!(root.parent(), Some(temp.as_path()));
                assert!(root.to_str().is_some());
                assert_eq!(entries(&root), 0);
                let outcome = exercise(&root);
                fs::write(root.join("completed"), format!("{TEST}:{token}:{outcome}")).unwrap();
                return;
            }

            let mut builder = tempfile::Builder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                builder.permissions(fs::Permissions::from_mode(0o700));
            }
            let dir = builder.prefix("a3-03-").tempdir_in(&temp).unwrap();
            let root = dir.path().canonicalize().unwrap();
            let token = root.file_name().unwrap().to_str().unwrap();
            assert!(token.is_ascii() && !token.is_empty() && !TEST.contains(token));
            assert_eq!(root.parent(), Some(temp.as_path()));
            assert!(root.to_str().is_some());
            assert_eq!(entries(&root), 0);
            let stdout = tempfile::tempfile().unwrap();
            let stderr = tempfile::tempfile().unwrap();
            let mut child = ChildGuard(
                Command::new(env::current_exe().unwrap())
                    .args(["--exact", TEST, "--skip", token])
                    .env(KEY, &root)
                    .current_dir(&root)
                    .stdout(stdout.try_clone().unwrap())
                    .stderr(stderr.try_clone().unwrap())
                    .spawn()
                    .unwrap(),
            );
            let status = loop {
                assert!(
                    start.elapsed() < Duration::from_secs(60),
                    "{TEST} timed out"
                );
                if let Some(status) = child.0.try_wait().unwrap() {
                    break status;
                }
                std::thread::yield_now();
            };
            let out = diagnostics(stdout);
            let err = diagnostics(stderr);
            assert_eq!(env::current_dir().unwrap().as_os_str(), cwd.as_os_str());
            assert!(
                status.success()
                    && out.contains(&format!("test {TEST} ... ok"))
                    && out.contains("test result: ok. 1 passed; 0 failed; 0 ignored;"),
                "{status}\n{out}\n{err}"
            );
            let marker = diagnostics(File::open(root.join("completed")).unwrap());
            #[cfg(target_os = "macos")]
            if marker == format!("{TEST}:{token}:unavailable-92") {
                writeln!(
                    io::stderr(),
                    "{marker}: macOS refused the native directory; disk scenario unavailable"
                )
                .unwrap();
                return;
            }
            assert_eq!(marker, format!("{TEST}:{token}:complete"));
            writeln!(io::stderr(), "{marker} {err}").unwrap();
        }

        fn check_file(path: &Path, expected: &[u8]) {
            let mut bytes = Vec::new();
            File::open(path)
                .unwrap()
                .take(expected.len() as u64 + 1)
                .read_to_end(&mut bytes)
                .unwrap();
            assert_eq!(bytes, expected, "{path:?}");
        }

        fn exercise(root: &Path) -> &'static str {
            let mut name = std::ffi::OsString::from("parent-");
            #[cfg(windows)]
            {
                use std::os::windows::ffi::OsStringExt;
                name.push(std::ffi::OsString::from_wide(&[0xd800]));
            }
            #[cfg(unix)]
            {
                use std::os::unix::ffi::OsStrExt;
                name.push(std::ffi::OsStr::from_bytes(&[0xff]));
            }
            let native = root.join(name);
            let literal = root.join("parent-�");
            assert!(native.to_str().is_none());
            if let Err(error) = fs::create_dir(&native) {
                #[cfg(target_os = "macos")]
                if error.raw_os_error() == Some(92) {
                    return "unavailable-92";
                }
                panic!("creating native parent: {error}");
            }
            fs::create_dir(&literal).unwrap();
            assert_ne!(
                native.canonicalize().unwrap(),
                literal.canonicalize().unwrap()
            );
            let source = root.join("file.bin");
            let explicit = root.join("explicit.bin");
            fs::write(&source, b"NEW").unwrap();
            let bundle = chunker_core::split_file(&source, &native, 1 << 20, None, |_| {})
                .unwrap()
                .bundle_path;
            assert_eq!(
                bundle.as_os_str(),
                native.join("file.bin.chunks").as_os_str()
            );
            env::set_current_dir(&bundle).unwrap();
            let resolved = Path::new(".").canonicalize().unwrap();
            assert_eq!(resolved, bundle);
            let destination = resolved.parent().unwrap().join("file.bin");
            let display = literal.join("file.bin");
            assert_eq!(destination.to_string_lossy(), display.to_str().unwrap());
            assert!(!destination.try_exists().unwrap() && !explicit.try_exists().unwrap());
            assert_eq!(entries(&literal), 0);
            check_file(&source, b"NEW");
            check_file(&bundle.join("part-0000.chk"), b"NEW");
            let send = session();
            let merge = |output: Option<&Path>, channel: u32| {
                let reply = send(json!({
                    "bundlePath": ".", "outputPath": output, "force": false,
                    "onProgress": format!("__CHANNEL__:{channel}")
                }));
                assert_eq!(entries(&literal), 0);
                reply
            };
            let progress = |channel| {
                [json!([channel, 0, {"operation":"Merge","current_chunk":0,
                "total_chunks":1,"bytes_processed":3,"total_bytes":3}])]
            };
            let (first, events) = merge(None, 1);
            check_file(&destination, b"NEW");
            assert!(!explicit.try_exists().unwrap());
            assert_eq!(events, progress(1));
            assert_eq!(
                first,
                Ok(json!({"destination_path":null, "display_path":display})),
                "default Merge response after checking restored NEW bytes and empty sibling"
            );

            fs::write(&destination, b"KEEP").unwrap();
            let (second, events) = merge(None, 2);
            assert!(events.is_empty());
            assert_eq!(
                second,
                Err(json!({"code":"DestinationAlreadyExists", "path":null,
                "message":format!("File already exists: {}", display.display())}))
            );
            check_file(&destination, b"KEEP");
            assert!(!explicit.try_exists().unwrap());

            let (third, events) = merge(Some(&explicit), 3);
            assert_eq!(third, Ok(json!({"destination_path":explicit})));
            assert_eq!(events, progress(3));
            check_file(&explicit, b"NEW");
            check_file(&destination, b"KEEP");
            check_file(&source, b"NEW");
            chunker_core::verify_bundle(&bundle, None, |_| {}).unwrap();
            assert_eq!(entries(&bundle), 2);
            assert_eq!(entries(&native), 2);
            assert_eq!(entries(root), 4);
            "complete"
        }
    }

    #[cfg(windows)]
    #[test]
    fn drive_relative_split() {
        use std::fs;
        use std::io::Read;
        use std::path::{Component, Path, Prefix};
        use std::process::{Command, Stdio};
        use std::time::Instant;

        const TEST: &str = "merge_command::drive_relative_split";
        const KEY: &str = "CHUNKER_GUI_DRIVE_FIXTURE";
        if let Some(expected) = std::env::var_os(KEY) {
            assert_eq!(
                std::env::args().skip(1).collect::<Vec<_>>(),
                ["--exact", TEST]
            );
            let root = std::env::current_dir().unwrap().canonicalize().unwrap();
            assert_eq!(root.as_os_str(), expected);
            assert_eq!(
                root.parent().unwrap(),
                std::env::temp_dir().canonicalize().unwrap()
            );
            assert!(
                root.file_name()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .starts_with("chunker-gui-")
            );
            let Some(Component::Prefix(prefix)) = root.components().next() else {
                panic!("missing drive")
            };
            let Prefix::VerbatimDisk(letter) = prefix.kind() else {
                panic!("expected a local fixture")
            };
            let drive = char::from(letter);
            let input = format!("{drive}:hello.bin");
            let source = root.join("hello.bin");
            assert_eq!(Path::new(&input).canonicalize().unwrap(), source);
            let check_bytes = |path: &Path| {
                let mut bytes = Vec::new();
                fs::File::open(path)
                    .unwrap()
                    .take(5)
                    .read_to_end(&mut bytes)
                    .unwrap();
                assert_eq!(bytes, b"data");
            };
            check_bytes(&source);
            let explicit = root.join("out").exists();
            let (output, spelling, location) = if explicit {
                (
                    Some("out"),
                    r"out\hello.bin.chunks".to_owned(),
                    root.join("out"),
                )
            } else {
                (None, format!("{input}.chunks"), root.clone())
            };
            assert_eq!(
                fs::read_dir(&root).unwrap().count(),
                1 + usize::from(explicit)
            );
            assert_eq!(
                Path::new(&spelling)
                    .parent()
                    .unwrap()
                    .canonicalize()
                    .unwrap(),
                location
            );
            if explicit {
                assert_eq!(fs::read_dir(&location).unwrap().count(), 0);
            }
            let bundle = location.join("hello.bin.chunks");
            let send = command_session("run_split");
            for reused in 0..=1 {
                let (response, events) = send(json!({
                    "inputPath": input, "outputDir": output, "chunkSizeMib": 1,
                    "onProgress": "__CHANNEL__:7"
                }));
                assert_eq!(
                    response,
                    Ok(json!({"bundle_path": spelling, "reused_chunks": reused}))
                );
                assert_eq!(
                    events,
                    [json!([7, 0, {"operation":"Split","current_chunk":0,
                    "total_chunks":1,"bytes_processed":4,"total_bytes":4}])]
                );
                let result = response.unwrap();
                let reported = Path::new(result["bundle_path"].as_str().unwrap());
                assert_eq!(reported.canonicalize().unwrap(), bundle);
                check_bytes(&source);
                assert_eq!(fs::read_dir(&root).unwrap().count(), 2);
                if explicit {
                    assert_eq!(fs::read_dir(&location).unwrap().count(), 1);
                }
                assert_eq!(fs::read_dir(&bundle).unwrap().count(), 2);
                assert_eq!(
                    chunker_core::load_manifest(&bundle)
                        .unwrap()
                        .original_file
                        .name,
                    "hello.bin"
                );
                check_bytes(&bundle.join("part-0000.chk"));
                chunker_core::verify_bundle(reported, None, |_| {}).unwrap();
            }
            return;
        }
        for explicit in [false, true] {
            let temp = tempfile::Builder::new()
                .prefix("chunker-gui-")
                .tempdir()
                .unwrap();
            fs::write(temp.path().join("hello.bin"), b"data").unwrap();
            if explicit {
                fs::create_dir(temp.path().join("out")).unwrap();
            }
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST])
                .current_dir(temp.path())
                .env(KEY, temp.path().canonicalize().unwrap())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let start = Instant::now();
            while child.try_wait().unwrap().is_none() {
                if start.elapsed() > Duration::from_secs(30) {
                    child.kill().unwrap();
                    child.wait().unwrap();
                    panic!("Split command child timed out");
                }
                std::thread::yield_now();
            }
            let result = child.wait_with_output().unwrap();
            let text = String::from_utf8(result.stdout).unwrap();
            assert!(
                result.status.success(),
                "{text} {}",
                String::from_utf8_lossy(&result.stderr)
            );
            assert!(
                text.contains(&format!("test {TEST} ... ok"))
                    && text.contains("1 passed; 0 failed"),
                "{text}"
            );
        }
    }

    #[test]
    fn folder_selection_preserves_error_spelling_and_appends_the_filename_once() {
        use std::fs;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let source = root.join("my  report.bin");
        fs::write(&source, b"NEW").unwrap();
        let bundle = chunker_core::split_file(&source, root, 1 << 20, None, |_| {})
            .unwrap()
            .bundle_path;
        let blocker = root.join("file");
        fs::write(&blocker, b"KEEP").unwrap();
        let folder = root.join("out");
        fs::create_dir(&folder).unwrap();
        let send = session();
        let select = |output: &std::path::Path, channel: u32| {
            send(json!({
                "bundlePath": bundle, "outputPath": output, "force": false,
                "onProgress": format!("__CHANNEL__:{channel}")
            }))
        };

        for (channel, output, reason) in [
            (1, root.join("missing/"), "Output directory does not exist"),
            (2, root.join("file/."), "Output path is not a directory"),
        ] {
            let (response, events) = select(&output, channel);
            assert!(events.is_empty());
            assert_eq!(
                response.unwrap_err(),
                json!({
                    "code": "Io", "path": null,
                    "message": format!("File system error: {reason}: {}", output.display())
                })
            );
            assert!(!root.join("missing").try_exists().unwrap());
            assert_eq!(fs::read_to_string(&blocker).unwrap(), "KEEP");
        }

        let (response, events) = select(&folder, 3);
        let destination = folder.join("my  report.bin");
        assert_eq!(response.unwrap(), json!({"destination_path": destination}));
        assert_eq!(
            events,
            [json!([3, 0, {"operation":"Merge","current_chunk":0,
            "total_chunks":1,"bytes_processed":3,"total_bytes":3}])]
        );
        assert_eq!(fs::read_to_string(destination).unwrap(), "NEW");
        assert_eq!(fs::read_dir(folder).unwrap().count(), 1);
        assert_eq!(fs::read_to_string(blocker).unwrap(), "KEEP");
    }

    #[test]
    fn changed_folder_is_not_a_new_selection() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let file = root.join("data.bin");
        std::fs::write(&file, b"NEW").unwrap();
        let bundle = chunker_core::split_file(&file, root, 1 << 20, None, |_| {})
            .unwrap()
            .bundle_path;
        std::fs::write(&file, b"OLD").unwrap();
        let send = session();
        let request = |output: &std::path::Path, force, channel: u32| {
            send(
                json!({"bundlePath": bundle, "outputPath": output, "force": force,
                        "onProgress": format!("__CHANNEL__:{channel}")}),
            )
        };
        let (first, events) = request(root, false, 1);
        assert!(events.is_empty());
        let error = first.unwrap_err();
        assert_eq!(
            error,
            json!({"code":"DestinationAlreadyExists","path":file,
            "message":format!("File already exists: {}", file.display())})
        );
        let saved = root.join("saved");
        std::fs::rename(&file, &saved).unwrap();
        std::fs::create_dir(&file).unwrap();
        let child = file.join("data.bin");
        std::fs::write(&child, b"KEEP").unwrap();
        let retry = std::path::Path::new(error["path"].as_str().unwrap());
        let (second, events) = request(retry, true, 2);
        assert_eq!(std::fs::read_to_string(&child).unwrap(), "KEEP");
        assert_eq!(std::fs::read_to_string(&saved).unwrap(), "OLD");
        assert!(events.is_empty());
        assert_eq!(
            second.as_ref().unwrap_err(),
            &json!({"code":"Io","path":null,
            "message":format!("File system error: Merge destination is a directory: {}. Choose another output file or folder.", file.display())})
        );
        assert_eq!(request(root, false, 3), (second, vec![]));
        std::fs::rename(&file, root.join("aside")).unwrap();
        let (result, events) = request(retry, true, 4);
        assert_eq!(result.unwrap(), json!({"destination_path":file}));
        assert_eq!(std::fs::read_to_string(file).unwrap(), "NEW");
        assert_eq!(
            events,
            [json!([4, 0, {"operation":"Merge","current_chunk":0,
            "total_chunks":1,"bytes_processed":3,"total_bytes":3}])]
        );
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::fs::File;
    use std::io::Write;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::rc::Rc;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use crate::error::GuiError;
    use crate::runner::{
        GuiOperation, JobRunner, ProgressPayload, ProgressSink, ShutdownDecision, ShutdownTarget,
        execute_split_with_guard,
    };

    use super::{ChannelProgressSink, apply_shutdown_event, run_worker_with_completion};

    #[derive(Default)]
    struct FakeMainThreadDispatcher {
        callbacks: RefCell<VecDeque<Box<dyn FnOnce() + Send>>>,
    }

    impl FakeMainThreadDispatcher {
        fn push(&self, cb: Box<dyn FnOnce() + Send>) {
            self.callbacks.borrow_mut().push_back(cb);
        }

        fn flush(&self) -> usize {
            let mut ran = 0usize;
            while let Some(cb) = self.callbacks.borrow_mut().pop_front() {
                cb();
                ran += 1;
            }
            ran
        }

        fn pending_len(&self) -> usize {
            self.callbacks.borrow().len()
        }
    }

    #[test]
    fn queued_quit_survives_later_close_and_executes_once_after_cleanup() {
        let runner = JobRunner::new();
        let dispatcher = Rc::new(FakeMainThreadDispatcher::default());
        let events = Rc::new(RefCell::new(Vec::<&'static str>::new()));

        let guard = runner.begin_job().expect("admit active job");
        let token = guard.cancel_token();

        // Native ExitRequested runs on the main thread, cancels the job, prevents immediate exit,
        // and records Pending(ExitApp). Notice delivery is not scheduled yet.
        let decision = apply_shutdown_event(
            &runner,
            ShutdownTarget::ExitApp,
            || events.borrow_mut().push("prevent_exit"),
            || events.borrow_mut().push("emit_cancelling_on_close"),
        );
        assert_eq!(decision, ShutdownDecision::DeferAndCancel);
        assert!(token.load(Ordering::Acquire));

        let dispatcher_sched = Arc::new(std::sync::Mutex::new(
            VecDeque::<Box<dyn FnOnce() + Send>>::new(),
        ));
        let sched_ref = Arc::clone(&dispatcher_sched);
        let destroy_calls = Arc::new(AtomicUsize::new(0));
        let exit_calls = Arc::new(AtomicUsize::new(0));
        let destroy_clone = Arc::clone(&destroy_calls);
        let exit_clone = Arc::clone(&exit_calls);
        let cleanup_ran = Arc::new(AtomicBool::new(false));
        let cleanup_flag = Arc::clone(&cleanup_ran);

        // Simulate worker running cleanup guard, finishing while native handler still holds flow,
        // and scheduling completion on main thread after JobGuard drops.
        let result = run_worker_with_completion(
            guard,
            runner.clone(),
            |g| {
                assert!(g.cancel_token().load(Ordering::Acquire));
                cleanup_flag.store(true, Ordering::Release);
                Ok::<_, GuiError>(())
            },
            move |cb| sched_ref.lock().unwrap().push_back(cb),
            move || {
                destroy_clone.fetch_add(1, Ordering::AcqRel);
            },
            move || {
                exit_clone.fetch_add(1, Ordering::AcqRel);
            },
        );
        assert!(result.is_ok());
        assert!(cleanup_ran.load(Ordering::Acquire));
        assert_eq!(dispatcher_sched.lock().unwrap().len(), 1);
        assert_eq!(exit_calls.load(Ordering::Acquire), 0);
        assert_eq!(destroy_calls.load(Ordering::Acquire), 0);

        // Before the scheduled main-thread callback fires, a later Window Close arrives:
        // CloseWindow proceeds without retiring the queued ExitApp.
        let close_decision = apply_shutdown_event(
            &runner,
            ShutdownTarget::CloseWindow,
            || events.borrow_mut().push("unexpected_prevent_close"),
            || events.borrow_mut().push("unexpected_emit_on_proceed"),
        );
        assert_eq!(close_decision, ShutdownDecision::ProceedNow);
        assert_eq!(
            *events.borrow(),
            vec!["prevent_exit", "emit_cancelling_on_close"]
        );
        assert!(runner.close_on_finish());

        // Drain into local dispatcher and flush: queued Quit executes exactly once even though window closed.
        while let Some(cb) = dispatcher_sched.lock().unwrap().pop_front() {
            dispatcher.push(cb);
        }
        assert_eq!(dispatcher.flush(), 1);
        assert_eq!(exit_calls.load(Ordering::Acquire), 1);
        assert_eq!(destroy_calls.load(Ordering::Acquire), 0);
        assert!(!runner.close_on_finish());

        // Second flush / delivery attempt invokes exit zero additional times.
        assert_eq!(dispatcher.pending_len(), 0);
        assert_eq!(runner.take_pending_shutdown(), None);
        assert_eq!(exit_calls.load(Ordering::Acquire), 1);
    }

    #[test]
    fn queued_shutdown_completes_on_cancellation_and_unwind_without_panicking_when_loop_stopped() {
        // 1. Cancellation path schedules CloseWindow once after cleanup.
        let runner_cancel = JobRunner::new();
        let guard_cancel = runner_cancel.begin_job().expect("admit cancelled job");
        assert_eq!(
            runner_cancel.request_shutdown(ShutdownTarget::CloseWindow),
            ShutdownDecision::DeferAndCancel
        );
        let queue_cancel = Arc::new(std::sync::Mutex::new(
            VecDeque::<Box<dyn FnOnce() + Send>>::new(),
        ));
        let queue_cancel_ref = Arc::clone(&queue_cancel);
        let destroy_calls = Arc::new(AtomicUsize::new(0));
        let exit_calls = Arc::new(AtomicUsize::new(0));
        let destroy_clone = Arc::clone(&destroy_calls);
        let exit_clone = Arc::clone(&exit_calls);

        let err = run_worker_with_completion(
            guard_cancel,
            runner_cancel.clone(),
            |_| Err::<(), GuiError>(GuiError::cancelled()),
            move |cb| queue_cancel_ref.lock().unwrap().push_back(cb),
            move || {
                destroy_clone.fetch_add(1, Ordering::AcqRel);
            },
            move || {
                exit_clone.fetch_add(1, Ordering::AcqRel);
            },
        )
        .expect_err("cancelled work propagates error");
        assert_eq!(err.code, "Cancelled");
        while let Some(cb) = queue_cancel.lock().unwrap().pop_front() {
            cb();
        }
        assert_eq!(destroy_calls.load(Ordering::Acquire), 1);
        assert_eq!(exit_calls.load(Ordering::Acquire), 0);
        assert_eq!(runner_cancel.take_pending_shutdown(), None);

        // 2. Panic unwind path drops guard first, still schedules ExitApp, and delivers once.
        let runner_panic = JobRunner::new();
        let guard_panic = runner_panic.begin_job().expect("admit panicking job");
        assert_eq!(
            runner_panic.request_shutdown(ShutdownTarget::ExitApp),
            ShutdownDecision::DeferAndCancel
        );
        let queue_panic = Arc::new(std::sync::Mutex::new(
            VecDeque::<Box<dyn FnOnce() + Send>>::new(),
        ));
        let queue_panic_ref = Arc::clone(&queue_panic);
        let panic_destroy = Arc::new(AtomicUsize::new(0));
        let panic_exit = Arc::new(AtomicUsize::new(0));
        let panic_destroy_clone = Arc::clone(&panic_destroy);
        let panic_exit_clone = Arc::clone(&panic_exit);
        let runner_for_panic = runner_panic.clone();

        let caught = catch_unwind(AssertUnwindSafe(move || {
            let _ = run_worker_with_completion(
                guard_panic,
                runner_for_panic,
                |_| -> Result<(), GuiError> { panic!("simulated worker failure") },
                move |cb| queue_panic_ref.lock().unwrap().push_back(cb),
                move || {
                    panic_destroy_clone.fetch_add(1, Ordering::AcqRel);
                },
                move || {
                    panic_exit_clone.fetch_add(1, Ordering::AcqRel);
                },
            );
        }));
        assert!(caught.is_err());
        assert_eq!(panic_exit.load(Ordering::Acquire), 0);
        while let Some(cb) = queue_panic.lock().unwrap().pop_front() {
            cb();
        }
        assert_eq!(panic_exit.load(Ordering::Acquire), 1);
        assert_eq!(panic_destroy.load(Ordering::Acquire), 0);

        // 3. Stopped event loop during scheduling/drop does not double-panic during cleanup.
        let runner_stopped = JobRunner::new();
        let guard_stopped = runner_stopped.begin_job().expect("admit stopped loop job");
        let stopped_res = run_worker_with_completion(
            guard_stopped,
            runner_stopped.clone(),
            |_| Ok::<_, GuiError>(42),
            |_cb| { /* stopped event loop drops callback without panicking */ },
            || {},
            || {},
        );
        assert_eq!(stopped_res.unwrap(), 42);
        let next = runner_stopped
            .begin_job()
            .expect("guard still released after stopped-loop schedule");
        drop(next);
    }

    #[test]
    fn closed_progress_channel_does_not_panic_or_skip_cleanup() {
        let send_attempts = Rc::new(RefCell::new(0usize));
        let attempts_ref = Rc::clone(&send_attempts);
        let mut sink = ChannelProgressSink::new(move |_payload: ProgressPayload| {
            *attempts_ref.borrow_mut() += 1;
            Err::<(), &str>("webview channel closed")
        });

        sink.emit(ProgressPayload {
            operation: GuiOperation::Split,
            current_chunk: 0,
            total_chunks: 1,
            bytes_processed: 512,
            total_bytes: 1024,
        });
        assert_eq!(*send_attempts.borrow(), 1);

        // Also run a real core operation through the failing channel sink and prove cleanup/slot release.
        let temp = tempfile::tempdir().unwrap();
        let src = temp.path().join("channel_closed.bin");
        let mut f = File::create(&src).unwrap();
        f.write_all(&vec![0xAB; 1024 * 1024]).unwrap();
        f.sync_all().unwrap();

        let runner = JobRunner::new();
        let guard = runner
            .begin_job()
            .expect("admit split with failing channel");
        let split_res = execute_split_with_guard(&guard, &src, Some(temp.path()), 1, &mut sink)
            .expect("closed progress channel must not abort or panic split");
        assert_eq!(
            split_res.bundle_path,
            temp.path().join("channel_closed.bin.chunks")
        );
        drop(guard);

        let next = runner
            .begin_job()
            .expect("slot must release normally after closed channel");
        drop(next);
    }

    #[test]
    fn worker_completion_waits_for_running_native_shutdown_handler() {
        let runner = JobRunner::new();
        let guard = runner.begin_job().expect("admit active job");
        let events = Rc::new(RefCell::new(Vec::<&'static str>::new()));
        let queued = Arc::new(std::sync::Mutex::new(
            VecDeque::<Box<dyn FnOnce() + Send>>::new(),
        ));
        let destroy_calls = Arc::new(AtomicUsize::new(0));
        let exit_calls = Arc::new(AtomicUsize::new(0));
        let cleanup_ran = Arc::new(AtomicBool::new(false));

        let mut worker_guard = Some(guard);
        let events_in_prevent = Rc::clone(&events);
        let runner_in_prevent = runner.clone();
        let queued_in_prevent = Arc::clone(&queued);
        let destroy_in_prevent = Arc::clone(&destroy_calls);
        let exit_in_prevent = Arc::clone(&exit_calls);
        let cleanup_in_prevent = Arc::clone(&cleanup_ran);

        let events_in_emit = Rc::clone(&events);

        let decision = apply_shutdown_event(
            &runner,
            ShutdownTarget::ExitApp,
            move || {
                events_in_prevent.borrow_mut().push("prevent_exit_entered");
                let guard = worker_guard.take().expect("worker guard available");
                let queue_ref = Arc::clone(&queued_in_prevent);
                let destroy_ref = Arc::clone(&destroy_in_prevent);
                let exit_ref = Arc::clone(&exit_in_prevent);
                let cleanup_ref = Arc::clone(&cleanup_in_prevent);

                // Worker finishes cleanup and schedules completion while native ExitRequested
                // handler is still executing (before prevent returns and before emit runs).
                let res = run_worker_with_completion(
                    guard,
                    runner_in_prevent.clone(),
                    move |g| {
                        assert!(g.cancel_token().load(Ordering::Acquire));
                        cleanup_ref.store(true, Ordering::Release);
                        Ok::<_, GuiError>(())
                    },
                    move |cb| {
                        queue_ref.lock().unwrap().push_back(cb);
                    },
                    move || {
                        destroy_ref.fetch_add(1, Ordering::AcqRel);
                    },
                    move || {
                        exit_ref.fetch_add(1, Ordering::AcqRel);
                    },
                );
                assert!(res.is_ok());
                assert!(cleanup_in_prevent.load(Ordering::Acquire));
                assert_eq!(
                    exit_in_prevent.load(Ordering::Acquire),
                    0,
                    "exit must not run while native shutdown handler is still executing"
                );
                assert_eq!(destroy_in_prevent.load(Ordering::Acquire), 0);
                assert_eq!(queued_in_prevent.lock().unwrap().len(), 1);
                assert!(runner_in_prevent.close_on_finish());
                events_in_prevent.borrow_mut().push("prevent_exit_done");
            },
            move || {
                events_in_emit.borrow_mut().push("emit_cancelling_on_close");
            },
        );

        assert_eq!(decision, ShutdownDecision::DeferAndCancel);
        assert_eq!(
            *events.borrow(),
            vec![
                "prevent_exit_entered",
                "prevent_exit_done",
                "emit_cancelling_on_close",
            ]
        );
        assert_eq!(queued.lock().unwrap().len(), 1);
        assert_eq!(exit_calls.load(Ordering::Acquire), 0);
        assert_eq!(destroy_calls.load(Ordering::Acquire), 0);
        assert!(runner.close_on_finish());

        // Drain the dispatcher callback on the main thread after native handler finishes.
        let mut drained = 0usize;
        while let Some(cb) = queued.lock().unwrap().pop_front() {
            cb();
            drained += 1;
        }
        assert_eq!(drained, 1);
        assert_eq!(exit_calls.load(Ordering::Acquire), 1);
        assert_eq!(destroy_calls.load(Ordering::Acquire), 0);
        assert!(!runner.close_on_finish());

        // Second drain / pending check adds zero calls.
        assert_eq!(queued.lock().unwrap().len(), 0);
        assert_eq!(runner.take_pending_shutdown(), None);
        assert_eq!(exit_calls.load(Ordering::Acquire), 1);
    }
}
