mod common;

use std::fs;
use std::io::{Cursor, ErrorKind, Read, Seek};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use chunker_core::error::ChunkerError;
use chunker_core::manifest::{load_manifest, validate_manifest};
use chunker_core::progress::ProgressEvent;
use chunker_core::split::{SplitSummary, split_file, split_with_reader_unstable};
use chunker_core::{BUFFER_SIZE, MIN_CHUNK_SIZE};

#[test]
fn drive_relative_names_are_invalid_for_readers() {
    let temp = common::make_temp_dir();
    for name in ["D:hello.bin", "d:hello.bin"] {
        let cancel = Arc::new(AtomicBool::new(true));
        let mut reader = common::BoundedReader::new(Cursor::new(b"x"), 2);
        let mut progress = 0;
        let err = split_with_reader_unstable(
            &mut reader,
            name,
            1,
            1,
            1,
            temp.path(),
            Some(&cancel),
            |_| progress += 1,
        )
        .unwrap_err();
        assert_eq!((reader.calls(), progress), (0, 0));
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 0);
        let reason = format!("Filename '{name}' contains illegal or control characters");
        assert_eq!(
            err.to_string(),
            format!("Invalid or unsafe filename: {reason}")
        );
        assert!(matches!(err, ChunkerError::InvalidFilename(s) if s == reason));
    }
}

mod folder_spelling {
    use super::*;
    use chunker_core::{merge_bundle, verify_bundle};
    use std::collections::BTreeMap;
    use std::ffi::OsString;
    use std::io::{self, Write};
    use std::path::PathBuf;

    const MARKER: &str = "part-0017.chk.tmp";
    type Tree = BTreeMap<OsString, Node>;
    #[derive(Debug, PartialEq, Eq)]
    enum Node {
        File(Vec<u8>),
        Directory(Tree),
        Link(PathBuf),
    }

    fn snapshot(dir: &Path) -> Tree {
        fs::read_dir(dir)
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                let path = entry.path();
                let meta = fs::symlink_metadata(&path).unwrap();
                #[cfg(windows)]
                let redirect = {
                    use std::os::windows::fs::MetadataExt;
                    meta.file_attributes() & 0x400 != 0
                };
                #[cfg(not(windows))]
                let redirect = meta.is_symlink();
                let node = if redirect {
                    Node::Link(fs::read_link(&path).unwrap())
                } else if meta.is_dir() {
                    Node::Directory(snapshot(&path))
                } else {
                    assert!(meta.is_file());
                    Node::File(read_file_content(&path))
                };
                (entry.file_name(), node)
            })
            .collect()
    }

    mod source_protection {
        use super::*;

        const MESSAGE: &str = "Split input is also a file managed by the output bundle. Choose a different output folder.";

        pub(super) fn refuse(root: &Path, input: &Path, output: &Path) {
            let before = snapshot(root);
            let mut events = Vec::new();
            let result = split_file(input, output, MIN_CHUNK_SIZE, None, |e| events.push(e));
            let unchanged = before == snapshot(root);
            assert!(
                unchanged && events.is_empty(),
                "input={input:?} intact={} unchanged={unchanged} events={events:?} result={result:?}",
                input.try_exists().unwrap()
            );
            let error = result.unwrap_err();
            assert_eq!(error.to_string(), format!("Invalid argument: {MESSAGE}"));
            assert!(matches!(error, ChunkerError::InvalidArgument(text) if text == MESSAGE));
        }

        fn direct(name: &str, size: usize, blocked: bool) {
            let tmp = common::make_temp_dir();
            let root = tmp.path();
            let bundle = root.join(format!("{name}.chunks"));
            fs::create_dir(&bundle).unwrap();
            let input = bundle.join(name);
            fs::write(&input, vec![9; size]).unwrap();
            if blocked {
                fs::create_dir(bundle.join("part-0000.chk.tmp")).unwrap();
            }
            refuse(root, &input, root);
        }

        #[test]
        fn manifest_temp_before_blocked_write() {
            direct("manifest.json.tmp", 73, true);
        }

        #[test]
        fn unused_chunk_temp_before_blocked_write() {
            direct("part-0009.chk.tmp", 73, true);
        }

        #[test]
        fn malformed_manifest() {
            direct("manifest.json", 73, false);
        }

        #[test]
        fn first_chunk_replacement() {
            direct("part-0000.chk", BUFFER_SIZE + 37, false);
        }

        #[test]
        fn surplus_chunk() {
            direct("part-0001.chk", 73, false);
        }

        #[test]
        fn zero_length_beyond_gap() {
            direct("part-10000.chk", 0, false);
        }

        #[test]
        fn reusable_chunk() {
            direct("part-0000.chk", 73, false);
        }

        #[test]
        fn verified_bundle_with_hard_linked_stale_temp() {
            let tmp = common::make_temp_dir();
            let root = tmp.path();
            let input = root.join("data.bin");
            fs::write(&input, b"original").unwrap();
            let bundle = split_file(&input, root, MIN_CHUNK_SIZE, None, |_| {})
                .unwrap()
                .bundle_path;
            let stale = bundle.join("part-10000.chk.tmp");
            fs::hard_link(&input, &stale).unwrap();
            verify_bundle(&bundle, None, |_| {}).unwrap();
            refuse(root, &input, root);
            verify_bundle(&bundle, None, |_| {}).unwrap();
        }

        #[test]
        fn cancelled_and_structurally_invalid_before_overlap() {
            let tmp = common::make_temp_dir();
            let root = tmp.path();
            let dir = root.join("manifest.json.chunks");
            let bad = dir.join("part-0009.chk");
            fs::create_dir_all(&bad).unwrap();
            let input = dir.join("manifest.json");
            fs::write(&input, b"original").unwrap();
            fs::write(dir.join("manifest.json.tmp"), b"keep").unwrap();
            let before = snapshot(root);
            let token = Arc::new(AtomicBool::new(true));
            let attempt = || {
                split_file(&input, root, MIN_CHUNK_SIZE, Some(&token), |_| {
                    panic!("progress")
                })
                .unwrap_err()
            };
            assert_cancelled(attempt());
            token.store(false, Ordering::Relaxed);
            let err = attempt();
            assert_eq!(
                err.to_string(),
                format!(
                    "I/O error: Split bundle member must be a regular file: {}",
                    bad.display()
                )
            );
            assert!(matches!(err, ChunkerError::Io(e) if e.kind()==ErrorKind::InvalidData));
            assert_eq!(before, snapshot(root));
        }

        #[test]
        fn unrelated_blocked_write_keeps_source() {
            let tmp = common::make_temp_dir();
            let root = tmp.path();
            let input = root.join("data.bin");
            let blocker = root.join("data.bin.chunks/part-0000.chk.tmp");
            fs::create_dir_all(&blocker).unwrap();
            fs::write(&input, b"safe").unwrap();
            let native = fs::File::create_new(&blocker).unwrap_err();
            let before = snapshot(root);
            let error =
                split_file(&input, root, MIN_CHUNK_SIZE, None, |_| panic!("progress")).unwrap_err();
            let inner = if native.kind() == ErrorKind::AlreadyExists {
                format!(
                    "Temporary file already exists: {}. If it is a leftover from an earlier run, remove it and retry.",
                    blocker.display()
                )
            } else {
                native.to_string()
            };
            assert_eq!(error.to_string(), format!("I/O error: {inner}"));
            assert!(matches!(error,ChunkerError::Io(e) if e.kind()==native.kind()));
            assert_eq!(before, snapshot(root));
        }

        fn round_trip(input: &Path, output: &Path, reused: usize) {
            let expected = read_file_content(input);
            let summary = split_file(input, output, MIN_CHUNK_SIZE, None, |_| {}).unwrap();
            assert_eq!(summary.reused_chunks, reused);
            verify_bundle(&summary.bundle_path, None, |_| {}).unwrap();
            let restore = common::make_temp_dir();
            let dest = restore.path().join("restored.bin");
            merge_bundle(&summary.bundle_path, Some(&dest), false, None, |_| {}).unwrap();
            assert_eq!(read_file_content(&dest), expected);
            assert_eq!(read_file_content(input), expected);
        }

        #[test]
        fn distinct_files_and_lookalikes_resume_and_replace() {
            let tmp = common::make_temp_dir();
            let root = tmp.path();
            let dir = root.join("part-9.chk.tmp.chunks");
            fs::create_dir(&dir).unwrap();
            let input = dir.join("part-9.chk.tmp");
            fs::write(&input, b"same").unwrap();
            fs::write(dir.join("manifest.json.tmp"), b"same").unwrap();
            fs::write(dir.join("part-0000.chk"), b"same").unwrap();
            round_trip(&input, root, 1);
            fs::write(&input, b"next").unwrap();
            round_trip(&input, root, 0);
            round_trip(&input, root, 1);
        }

        #[test]
        fn managed_names_are_safe_in_other_outputs() {
            for name in [
                "manifest.json.tmp",
                "part-0009.chk.tmp",
                "manifest.json",
                "part-0000.chk",
                "part-0001.chk",
            ] {
                let tmp = common::make_temp_dir();
                let input = tmp.path().join(name);
                fs::write(&input, b"data").unwrap();
                round_trip(&input, tmp.path(), 0);
                round_trip(&input, &tmp.path().join("other"), 0);
            }
        }

        #[cfg(any(windows, unix))]
        #[test]
        fn linked_source_and_unrelated_links() {
            let tmp = common::make_temp_dir();
            let root = tmp.path();
            let dir = root.join("data.bin.chunks");
            fs::create_dir(&dir).unwrap();
            let target = dir.join("manifest.json.tmp");
            fs::write(&target, b"original").unwrap();
            let input = root.join("data.bin");
            if !link(&target, &input, false) {
                return;
            }
            assert_eq!(
                fs::canonicalize(&input).unwrap(),
                fs::canonicalize(&target).unwrap()
            );
            refuse(root, &input, chunker_core::safe_parent(&input));
            let safe = root.join("safe");
            let other = safe.join("data.bin.chunks");
            fs::create_dir_all(&other).unwrap();
            let ignored = other.join("part-0009.chk.tmp");
            assert!(link(&target, &ignored, false));
            let old = fs::read_link(&ignored).unwrap();
            round_trip(&input, &safe, 0);
            assert_eq!(fs::read_link(ignored).unwrap(), old);
        }

        #[cfg(any(windows, unix))]
        #[test]
        fn linked_parent_and_hard_link_to_member() {
            let tmp = common::make_temp_dir();
            let root = tmp.path();
            let parent = root.join("out");
            let dir = parent.join("data.bin.chunks");
            fs::create_dir_all(&dir).unwrap();
            let input = root.join("data.bin");
            fs::write(&input, b"data").unwrap();
            fs::hard_link(&input, dir.join("part-0000.chk")).unwrap();
            refuse(root, &input, &parent);
            let alias = root.join("alias");
            if !link(&parent, &alias, true) {
                return;
            }
            assert_eq!(
                fs::canonicalize(&alias).unwrap(),
                fs::canonicalize(&parent).unwrap()
            );
            refuse(root, &input, &alias);
        }

        #[test]
        #[cfg(windows)]
        fn windows_short_alias() {
            let tmp = common::make_temp_dir();
            let root = tmp.path();
            let dir = root.join("MANIFE~1.TMP.chunks");
            fs::create_dir(&dir).unwrap();
            let input = dir.join("MANIFE~1.TMP");
            let target = dir.join("manifest.json.tmp");
            fs::write(&target, b"only file").unwrap();
            if !input.try_exists().unwrap() {
                writeln!(
                    io::stderr(),
                    "Short alias MANIFE~1.TMP unavailable on fixture volume"
                )
                .unwrap();
                return;
            }
            assert_eq!(
                fs::canonicalize(&input).unwrap(),
                fs::canonicalize(&target).unwrap()
            );
            assert_eq!(read_file_content(&input), b"only file");
            fs::create_dir(dir.join("part-0000.chk.tmp")).unwrap();
            refuse(root, &input, root);
            writeln!(
                io::stderr(),
                "Short alias MANIFE~1.TMP verified and refused"
            )
            .unwrap();
        }

        #[test]
        fn actual_case_alias() {
            let tmp = common::make_temp_dir();
            let root = tmp.path();
            let dir = root.join("MANIFEST.JSON.TMP.chunks");
            fs::create_dir(&dir).unwrap();
            let input = dir.join("MANIFEST.JSON.TMP");
            let target = dir.join("manifest.json.tmp");
            fs::write(&target, b"case").unwrap();
            if input.try_exists().unwrap() {
                assert_eq!(read_file_content(&input), b"case");
                refuse(root, &input, root);
            } else {
                writeln!(
                    io::stderr(),
                    "Case alias unavailable; testing distinct spellings"
                )
                .unwrap();
                fs::write(&input, b"distinct").unwrap();
                round_trip(&input, root, 0);
            }
        }
    }

    #[cfg(windows)]
    mod drive_relative {
        use super::*;
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        // Only the exact child test can use the parent's newly prepared fixture.
        fn isolated(case: &str, name: &str, data: &[u8], check: impl FnOnce(&Path, char)) {
            const KEY: &str = "CHUNKER_CORE_DRIVE_FIXTURE";
            let test = format!("folder_spelling::drive_relative::{case}");
            if let Some(expected) = std::env::var_os(KEY) {
                assert_eq!(
                    std::env::args().skip(1).collect::<Vec<_>>(),
                    ["--exact", &test]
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
                        .starts_with("chunker-core-")
                );
                let Some(std::path::Component::Prefix(prefix)) = root.components().next() else {
                    panic!("missing drive")
                };
                let std::path::Prefix::VerbatimDisk(drive) = prefix.kind() else {
                    panic!("expected a local fixture")
                };
                let drive = char::from(drive);
                assert_eq!(
                    Path::new(&format!("{drive}:{name}"))
                        .canonicalize()
                        .unwrap(),
                    root.join(name)
                );
                assert_eq!(read_file_content(&root.join(name)), data);
                assert_eq!(snapshot(&root).len(), 1);
                check(&root, drive);
                return;
            }
            let tmp = tempfile::Builder::new()
                .prefix("chunker-core-")
                .tempdir()
                .unwrap();
            fs::write(tmp.path().join(name), data).unwrap();
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &test])
                .env(KEY, tmp.path().canonicalize().unwrap())
                .current_dir(tmp.path())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let start = Instant::now();
            while child.try_wait().unwrap().is_none() {
                if start.elapsed() > Duration::from_secs(30) {
                    child.kill().unwrap();
                    child.wait().unwrap();
                    panic!("{test} timed out");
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
                text.contains(&format!("test {test} ... ok"))
                    && text.contains("1 passed; 0 failed"),
                "{text}"
            );
        }

        #[test]
        fn source_protection_drive_alias() {
            isolated(
                "source_protection_drive_alias",
                "data.bin",
                b"original",
                |root, drive| {
                    let dir = root.join("data.bin.chunks");
                    fs::create_dir(&dir).unwrap();
                    fs::hard_link(root.join("data.bin"), dir.join("manifest.json.tmp")).unwrap();
                    source_protection::refuse(root, Path::new(&format!("{drive}:data.bin")), root);
                },
            );
        }

        fn round_trip(case: &str, name: &str, explicit: bool, lower: bool, bytes: &[u8]) {
            isolated(case, name, bytes, |root, drive| {
                let letter = if lower {
                    drive.to_ascii_lowercase()
                } else {
                    drive
                };
                let input = PathBuf::from(format!("{letter}:{name}"));
                let (parent, spelling, location) = if explicit {
                    fs::create_dir("out").unwrap();
                    (
                        Path::new("out"),
                        format!(r"out\{name}.chunks"),
                        root.join("out"),
                    )
                } else {
                    (
                        input.parent().unwrap(),
                        format!("{letter}:{name}.chunks"),
                        root.to_owned(),
                    )
                };
                assert_eq!(parent.canonicalize().unwrap(), location);
                let bundle = location.join(format!("{name}.chunks"));
                for attempt in 0..2 {
                    let mut progress = 0;
                    let summary =
                        split_file(&input, parent, MIN_CHUNK_SIZE, None, |_| progress += 1)
                            .unwrap();
                    let chunks = usize::from(!bytes.is_empty());
                    assert_eq!(summary.bundle_path.as_os_str(), spelling.as_str());
                    assert_eq!(summary.reused_chunks, attempt * chunks);
                    assert_eq!(progress, chunks);
                    assert_eq!(summary.bundle_path.canonicalize().unwrap(), bundle);
                    assert_eq!(read_file_content(&root.join(name)), bytes);
                    let manifest = load_manifest(&bundle).unwrap();
                    assert_eq!(manifest.original_file.name, name);
                    assert_eq!(manifest.original_file.size_bytes, bytes.len() as u64);
                    assert_eq!(
                        manifest.original_file.blake3,
                        blake3::hash(bytes).to_hex().as_str()
                    );
                    assert_eq!(manifest.total_chunks, chunks);
                    assert_eq!(manifest.chunks.len(), chunks);
                    assert_eq!(snapshot(root).len(), 2);
                    if explicit {
                        assert_eq!(snapshot(&location).len(), 1);
                    }
                    assert_eq!(snapshot(&bundle).len(), 1 + chunks);
                    if chunks == 1 {
                        assert_eq!(read_file_content(&bundle.join("part-0000.chk")), bytes);
                    }
                    verify_bundle(&summary.bundle_path, None, |_| {}).unwrap();
                }
            });
        }

        #[test]
        fn default_output() {
            round_trip("default_output", "hello.bin", false, false, b"test");
        }

        #[test]
        fn explicit_output() {
            round_trip("explicit_output", "hello.bin", true, false, b"test");
        }

        #[test]
        fn lowercase_unicode() {
            round_trip("lowercase_unicode", "résumé 1.tar.gz", false, true, b"test");
        }

        #[test]
        fn empty_file() {
            round_trip("empty_file", "empty.bin", false, false, b"");
        }

        #[test]
        fn error_order() {
            isolated("error_order", "hello.bin", b"test", |root, drive| {
                fs::create_dir("folder").unwrap();
                let before = snapshot(root);
                let fail = |tail: &str, size, cancelled| {
                    let token = Arc::new(AtomicBool::new(cancelled));
                    let mut progress = 0;
                    let input = PathBuf::from(format!("{drive}:{tail}"));
                    let err = split_file(&input, root, size, Some(&token), |_| progress += 1)
                        .unwrap_err();
                    assert_eq!(progress, 0);
                    assert_eq!(snapshot(root), before);
                    err
                };
                let err = fail("bad?", MIN_CHUNK_SIZE - 1, true);
                let reason = "chunk size 1048575 is below MIN_CHUNK_SIZE (1048576)";
                assert_eq!(err.to_string(), format!("Invalid argument: {reason}"));
                assert!(matches!(err, ChunkerError::InvalidArgument(s) if s == reason));
                let err = fail("bad?", MIN_CHUNK_SIZE, true);
                let reason =
                    format!("Filename '{drive}:bad?' contains illegal or control characters");
                assert_eq!(
                    err.to_string(),
                    format!("Invalid or unsafe filename: {reason}")
                );
                assert!(matches!(err, ChunkerError::InvalidFilename(s) if s == reason));
                for name in ["hello.bin", "missing.bin"] {
                    let err = fail(name, MIN_CHUNK_SIZE, true);
                    assert_eq!(err.to_string(), "Operation cancelled by user");
                    assert!(matches!(err, ChunkerError::Cancelled));
                }
                let expected = fs::metadata(root.join("missing.bin")).unwrap_err();
                assert_eq!(expected.kind(), ErrorKind::NotFound);
                let err = fail("missing.bin", MIN_CHUNK_SIZE, false);
                assert_eq!(err.to_string(), format!("I/O error: {expected}"));
                assert!(
                    matches!(err, ChunkerError::Io(e) if e.kind() == ErrorKind::NotFound && e.raw_os_error() == expected.raw_os_error())
                );
                let err = fail("folder", MIN_CHUNK_SIZE, false);
                let reason = format!("Split input must be a regular file: {drive}:folder");
                assert_eq!(err.to_string(), format!("Invalid argument: {reason}"));
                assert!(matches!(err, ChunkerError::InvalidArgument(s) if s == reason));
            });
        }
    }

    fn source(root: &Path, sub: &str, name: &str, data: &[u8]) -> PathBuf {
        let dir = root.join(sub);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        fs::write(&path, data).unwrap();
        path
    }

    fn success(input: &Path, parent: &Path, reused: usize) -> PathBuf {
        let summary = split_file(input, parent, MIN_CHUNK_SIZE, None, |_| {}).unwrap();
        let expected = parent.join(format!(
            "{}.chunks",
            input.file_name().unwrap().to_str().unwrap()
        ));
        assert_eq!(summary.bundle_path.as_os_str(), expected.as_os_str());
        assert_eq!(summary.reused_chunks, reused);
        verify_bundle(&expected, None, |_| {}).unwrap();
        expected
    }

    fn restored(bundle: &Path) -> Vec<u8> {
        verify_bundle(bundle, None, |_| {}).unwrap();
        let temp = common::make_temp_dir();
        let dest = temp.path().join("restored");
        merge_bundle(bundle, Some(&dest), false, None, |_| {}).unwrap();
        read_file_content(&dest)
    }

    fn conflict(err: ChunkerError, path: &Path) {
        let expected = format!(
            "A bundle folder already exists with a different spelling: {}. Choose another output folder to keep both backups, or match the existing spelling to resume or replace it.",
            path.display()
        );
        assert!(
            matches!(&err,ChunkerError::Io(e) if e.kind()==ErrorKind::AlreadyExists && e.to_string()==expected),
            "{err:?}"
        );
        assert_eq!(err.to_string(), format!("I/O error: {expected}"));
    }

    #[test]
    fn two_sources_preserve_original() {
        let tmp = common::make_temp_dir();
        let a = source(tmp.path(), "a", "Trip.bin", b"OLD");
        let b = source(tmp.path(), "b", "trip.bin", b"NEW");
        let out = tmp.path().join("out");
        let original = success(&a, &out, 0);
        let requested = out.join("trip.bin.chunks");
        fs::write(original.join(MARKER), b"keep").unwrap();
        let before = snapshot(&out);
        assert_eq!(before.keys().collect::<Vec<_>>(), ["Trip.bin.chunks"]);
        let shared = resolves(&requested);
        let mut progress = vec![];
        let result = split_file(&b, &out, MIN_CHUNK_SIZE, None, |event| {
            progress.push(event.bytes_processed)
        });
        let after = snapshot(&out);
        let merged = restored(&original);
        writeln!(io::stderr().lock(),"stored={:?} requested={requested:?} shared={shared} result={result:?} progress={progress:?} original=OLD after={merged:?} marker={} verify=ok",before.keys(),resolves(&original.join(MARKER))).unwrap();
        if shared {
            conflict(result.unwrap_err(), &requested);
            assert!(progress.is_empty());
            assert_eq!(after, before);
        } else {
            assert_eq!(
                result.unwrap().bundle_path.as_os_str(),
                requested.as_os_str()
            );
            assert_eq!(progress, [3]);
            assert_eq!(after.len(), 2);
            assert_eq!(
                after[original.file_name().unwrap()],
                before[original.file_name().unwrap()]
            );
            assert_eq!(restored(&requested), b"NEW");
            assert_eq!(success(&b, &out, 1), requested);
            assert_eq!(snapshot(&out), after);
        }
        assert_eq!(merged, b"OLD");
        assert_eq!(read_file_content(&original.join(MARKER)), b"keep");
    }

    fn native_error(err: ChunkerError, expected: &io::Error) {
        let ChunkerError::Io(actual) = &err else {
            panic!("unexpected error {err:?}")
        };
        assert_eq!(actual.kind(), expected.kind());
        assert_eq!(actual.raw_os_error(), expected.raw_os_error());
        assert_eq!(err.to_string(), format!("I/O error: {expected}"));
    }

    // The volume may have stored a different representation of an accented
    // name. Derive the expected branch from the actual listing and lookup.
    fn try_spelling(input: &Path, parent: &Path, data: &[u8]) {
        let before = snapshot(parent);
        let path = parent.join(format!(
            "{}.chunks",
            input.file_name().unwrap().to_str().unwrap()
        ));
        let name = path.file_name().unwrap();
        let found = resolves(&path);
        let exact = before.contains_key(name);
        writeln!(
            io::stderr().lock(),
            "parent={parent:?} stored={:?} requested={name:?} found={found} exact={exact}",
            before.keys()
        )
        .unwrap();
        let mut progress = vec![];
        let result = split_file(input, parent, MIN_CHUNK_SIZE, None, |e| {
            progress.push(e.bytes_processed)
        });
        if found && !exact {
            conflict(result.unwrap_err(), &path);
            assert!(progress.is_empty());
            assert_eq!(snapshot(parent), before);
        } else {
            let summary = result.unwrap();
            assert_eq!(summary.bundle_path.as_os_str(), path.as_os_str());
            assert_eq!(restored(&path), data);
            let after = snapshot(parent);
            assert_eq!(after.len(), before.len() + usize::from(!found));
            for (key, value) in before {
                if key != name {
                    assert_eq!(after[&key], value);
                }
            }
        }
    }

    fn seeded_folder(stored: &str, entries: &[&str], payload: &[u8]) {
        let tmp = common::make_temp_dir();
        let input = source(tmp.path(), "src", "trip.bin", payload);
        let out = tmp.path().join("out");
        let dir = out.join(stored);
        fs::create_dir_all(&dir).unwrap();
        for name in entries {
            if *name == "part-9999.chk" {
                fs::create_dir(dir.join(name)).unwrap();
            } else {
                fs::write(dir.join(name), b"keep").unwrap();
            }
        }
        assert_eq!(snapshot(&dir).len(), entries.len());
        try_spelling(&input, &out, payload);
    }

    #[test]
    fn genuinely_empty_folder() {
        seeded_folder("Trip.bin.chunks", &[], b"NEW");
    }

    #[test]
    fn unrelated_only_and_zero_input() {
        seeded_folder("Trip.bin.chunks", &["notes"], b"");
    }

    #[test]
    fn suffix_and_stale_temp_only() {
        seeded_folder("trip.bin.CHUNKS", &[MARKER], b"NEW");
    }

    #[test]
    fn partial_without_manifest() {
        seeded_folder("Trip.bin.chunks", &["part-0000.chk", MARKER], b"NEW");
    }

    #[test]
    fn damaged_manifest() {
        seeded_folder("Trip.bin.chunks", &["manifest.json", MARKER], b"NEW");
    }

    #[test]
    fn folder_conflict_precedes_invalid_member() {
        seeded_folder("Trip.bin.chunks", &["part-9999.chk", MARKER], b"NEW");
    }

    #[test]
    fn accented_case() {
        let tmp = common::make_temp_dir();
        let input = source(tmp.path(), "src", "é.bin", b"NEW");
        let out = tmp.path().join("out");
        let old = out.join("É.bin.chunks");
        fs::create_dir_all(&old).unwrap();
        fs::write(old.join(MARKER), b"keep").unwrap();
        try_spelling(&input, &out, b"NEW");
    }

    #[test]
    fn composed_and_decomposed_names() {
        for (stored, typed) in [("é.bin", "e\u{301}.bin"), ("e\u{301}.bin", "é.bin")] {
            let tmp = common::make_temp_dir();
            let input = source(tmp.path(), "src", typed, b"NEW");
            let out = tmp.path().join("out");
            let old = out.join(format!("{stored}.chunks"));
            fs::create_dir_all(&old).unwrap();
            fs::write(old.join(MARKER), b"keep").unwrap();
            try_spelling(&input, &out, b"NEW");
        }
    }

    #[test]
    fn same_source_typed_differently() {
        let tmp = common::make_temp_dir();
        let input = source(tmp.path(), "src", "Trip.bin", b"OLD");
        let alias = input.with_file_name("trip.bin");
        let out = tmp.path().join("out");
        let dir = success(&input, &out, 0);
        fs::write(dir.join(MARKER), b"keep").unwrap();
        if resolves(&alias) {
            assert_eq!(read_file_content(&alias), b"OLD");
            try_spelling(&alias, &out, b"OLD");
            assert_eq!(restored(&dir), b"OLD");
        } else {
            writeln!(
                io::stderr().lock(),
                "typed-case retry unavailable: {alias:?} does not open the original source"
            )
            .unwrap();
        }
    }

    #[test]
    fn exact_retry_and_replacement() {
        let tmp = common::make_temp_dir();
        let a = source(tmp.path(), "a", "Trip.bin", b"OLD");
        let b = source(tmp.path(), "b", "Trip.bin", b"NEW");
        let out = tmp.path().join("Backups");
        let dir = success(&a, &out, 0);
        let alternate = tmp.path().join("backups");
        let parent = if resolves(&alternate) {
            &alternate
        } else {
            &out
        };
        success(&a, parent, 1);
        assert_eq!(restored(&dir), b"OLD");
        success(&b, parent, 0);
        assert_eq!(restored(&dir), b"NEW");
        fs::write(dir.join(MARKER), b"keep").unwrap();
        let other = source(tmp.path(), "c", "trip.bin", b"other");
        let before = snapshot(&out);
        let separate = success(&other, &tmp.path().join("separate"), 0);
        assert_eq!(restored(&separate), b"other");
        assert_eq!(snapshot(&out), before);
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn supplied_link_spelling() {
        let tmp = common::make_temp_dir();
        let input = source(tmp.path(), "a", "Trip.bin", b"OLD");
        let alias = tmp.path().join("b").join("trip.bin");
        fs::create_dir(alias.parent().unwrap()).unwrap();
        if !link(&input, &alias, false) {
            return;
        }
        let out = tmp.path().join("out");
        let dir = success(&input, &out, 0);
        fs::write(dir.join(MARKER), b"keep").unwrap();
        let links = snapshot(alias.parent().unwrap());
        assert_eq!(read_file_content(&alias), b"OLD");
        try_spelling(&alias, &out, b"OLD");
        assert_eq!(links, snapshot(alias.parent().unwrap()));
        assert_eq!(read_file_content(&input), b"OLD");
        assert_eq!(restored(&dir), b"OLD");
    }

    #[test]
    fn earlier_errors_win() {
        let tmp = common::make_temp_dir();
        let out = tmp.path().join("out");
        let dir = out.join("Trip.bin.chunks");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(MARKER), b"keep").unwrap();
        let before = snapshot(&out);
        let input = source(tmp.path(), "source", "trip.bin", b"NEW");
        let missing = tmp.path().join("trip.bin");
        let token = Arc::new(AtomicBool::new(true));
        let mut progress = 0;
        assert_cancelled(
            split_file(&input, &out, MIN_CHUNK_SIZE, Some(&token), |_| {
                progress += 1
            })
            .unwrap_err(),
        );
        native_error(
            split_file(&missing, &out, MIN_CHUNK_SIZE, None, |_| progress += 1).unwrap_err(),
            &fs::metadata(&missing).unwrap_err(),
        );
        let err = split_with_reader_unstable(
            &mut StrictZeroIoReader,
            "trip.bin",
            250_000,
            1,
            1,
            &out,
            None,
            |_| progress += 1,
        )
        .unwrap_err();
        assert!(matches!(err, ChunkerError::InvalidManifest(_)));
        assert_eq!(
            err.to_string(),
            "Invalid manifest: Manifest exceeds the 33554432-byte size limit"
        );
        assert_eq!(progress, 0);
        assert_eq!(snapshot(&out), before);
    }

    #[test]
    fn native_file_blocker() {
        for stored in ["trip.bin.chunks", "Trip.bin.chunks"] {
            let tmp = common::make_temp_dir();
            let input = source(tmp.path(), "src", "trip.bin", b"NEW");
            let blocker = source(tmp.path(), "out", stored, b"blocker");
            let out = blocker.parent().unwrap();
            let requested = out.join("trip.bin.chunks");
            let before = snapshot(out);
            if resolves(&requested) {
                let control = source(tmp.path(), "scratch", "control", b"file");
                let expected = fs::create_dir_all(&control).unwrap_err();
                let mut progress = 0;
                let err =
                    split_file(&input, out, MIN_CHUNK_SIZE, None, |_| progress += 1).unwrap_err();
                native_error(err, &expected);
                assert_eq!(progress, 0);
                assert_eq!(snapshot(out), before);
            } else {
                assert_eq!(restored(&success(&input, out, 0)), b"NEW");
            }
            assert_eq!(read_file_content(&blocker), b"blocker");
        }
    }

    #[cfg(any(windows, unix))]
    #[test]
    fn non_text_siblings_remain_distinct() {
        let tmp = common::make_temp_dir();
        let input = source(tmp.path(), "a", "Trip.bin", b"OLD");
        let out = tmp.path().join("out");
        let dir = success(&input, &out, 0);
        #[cfg(windows)]
        let names = {
            use std::os::windows::ffi::OsStringExt;
            [
                OsString::from_wide(&[0xd800]),
                OsString::from_wide(&[0xd801]),
            ]
        };
        #[cfg(unix)]
        let names = {
            use std::os::unix::ffi::OsStringExt;
            [
                OsString::from_vec(vec![0xfe]),
                OsString::from_vec(vec![0xff]),
            ]
        };
        assert_ne!(names[0], names[1]);
        assert_eq!(names[0].to_string_lossy(), names[1].to_string_lossy());
        for parent in [&out, &dir] {
            for (name, bytes) in names.iter().zip([b"one", b"two"]) {
                let attempt = fs::File::create_new(parent.join(name));
                match attempt {
                    Ok(mut file) => file.write_all(bytes).unwrap(),
                    Err(e)
                        if matches!(e.kind(), ErrorKind::InvalidInput | ErrorKind::Unsupported)
                            || (cfg!(windows) && matches!(e.raw_os_error(), Some(123 | 1113)))
                            || (cfg!(target_os = "macos") && e.raw_os_error() == Some(92)) =>
                    {
                        writeln!(
                            io::stderr().lock(),
                            "native name {name:?} unavailable in {parent:?}: {e:?}"
                        )
                        .unwrap();
                        return;
                    }
                    Err(e) => panic!("unexpected native name error: {e:?}"),
                }
            }
            let stored = snapshot(parent);
            assert_eq!(stored[&names[0]], Node::File(b"one".to_vec()));
            assert_eq!(stored[&names[1]], Node::File(b"two".to_vec()));
        }
        let before = snapshot(&out);
        success(&input, &out, 1);
        assert_eq!(snapshot(&out), before);
        let b = source(tmp.path(), "b", "trip.bin", b"NEW");
        try_spelling(&b, &out, b"NEW");
    }

    fn backtrack(relative: &str, through_last: &str) {
        let tmp = common::make_temp_dir();
        let a = source(tmp.path(), "a", "Trip.bin", b"OLD");
        let b = source(tmp.path(), "b", "trip.bin", b"NEW");
        let out = tmp.path().join("out");
        let original = success(&a, &out, 0);
        fs::write(original.join(MARKER), b"keep").unwrap();
        fs::create_dir(out.join("known")).unwrap();
        let parent = out.join(relative);
        let requested = parent.join("trip.bin.chunks");
        let prefix = fs::metadata(out.join(through_last));
        let found = resolves(&requested);
        let before = snapshot(&out);
        writeln!(
            io::stderr().lock(),
            "path={relative} found={found} prefix={:?}",
            prefix.as_ref().map(|m| m.is_dir())
        )
        .unwrap();
        if let (false, Err(expected)) = (found, prefix.as_ref()) {
            let mut progress = 0;
            let err = split_file(&b, &parent, MIN_CHUNK_SIZE, None, |_| progress += 1).unwrap_err();
            native_error(err, expected);
            assert_eq!(progress, 0);
            assert_eq!(snapshot(&out), before);
        } else if resolves(&parent) {
            try_spelling(&b, &parent, b"NEW");
        } else {
            assert!(prefix.unwrap().is_dir());
            let dir = success(&b, &parent, 0);
            assert_eq!(restored(&dir), b"NEW");
        }
        assert_eq!(
            snapshot(&out)[original.file_name().unwrap()],
            before[original.file_name().unwrap()]
        );
        assert_eq!(restored(&original), b"OLD");
    }

    #[test]
    fn missing_then_parent() {
        backtrack("missing/..", "missing/..");
    }

    #[test]
    fn backtrack_inside_backup() {
        backtrack(
            "Trip.bin.chunks/missing/../..",
            "Trip.bin.chunks/missing/../..",
        );
    }

    #[test]
    fn last_parent_must_resolve() {
        backtrack("known/../missing/..", "known/../missing/..");
    }

    #[test]
    fn missing_tail_after_resolved_parent() {
        backtrack("known/../new/sub", "known/..");
    }

    #[cfg(any(windows, unix))]
    #[test]
    fn linked_output_and_resolved_prefix() {
        let tmp = common::make_temp_dir();
        let a = source(tmp.path(), "a", "Trip.bin", b"OLD");
        let b = source(tmp.path(), "b", "trip.bin", b"NEW");
        let out = tmp.path().join("out");
        let original = success(&a, &out, 0);
        let alias = tmp.path().join("alias");
        if !link(&out, &alias, true) {
            return;
        }
        let target = fs::read_link(&alias).unwrap();
        success(&a, &alias, 1);
        fs::write(original.join(MARKER), b"keep").unwrap();
        try_spelling(&b, &alias, b"NEW");
        let known = out.join("known");
        fs::create_dir(&known).unwrap();
        let parent = alias.join("known/../nested");
        let bundle = success(&b, &parent, 0);
        assert_eq!(restored(&bundle), b"NEW");
        assert_eq!(fs::read_link(&alias).unwrap(), target);
        assert_eq!(restored(&original), b"OLD");
        assert_eq!(read_file_content(&original.join(MARKER)), b"keep");
    }

    #[test]
    fn empty_output_child() {
        const FLAG: &str = "CHUNKER_TEST_EMPTY_SPLIT_PARENT";
        if let Some(child_dir) = std::env::var_os(FLAG) {
            assert_eq!(
                std::env::current_dir().unwrap().canonicalize().unwrap(),
                Path::new(&child_dir).canonicalize().unwrap()
            );
            let a = source(Path::new("."), "a", "Trip.bin", b"OLD");
            let b = source(Path::new("."), "b", "trip.bin", b"NEW");
            let out = Path::new("");
            let dir = success(&a, out, 0);
            success(&a, out, 1);
            assert_eq!(dir.as_os_str(), "Trip.bin.chunks");
            let requested = Path::new("trip.bin.chunks");
            let before = snapshot(Path::new("."));
            if resolves(requested) {
                let mut progress = 0;
                let err = split_file(&b, out, MIN_CHUNK_SIZE, None, |_| progress += 1).unwrap_err();
                conflict(err, requested);
                assert_eq!(progress, 0);
                assert_eq!(snapshot(Path::new(".")), before);
            } else {
                assert_eq!(restored(&success(&b, out, 0)), b"NEW");
            }
            assert_eq!(restored(&dir), b"OLD");
            return;
        }
        let tmp = common::make_temp_dir();
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "folder_spelling::empty_output_child"])
            .env(FLAG, tmp.path())
            .current_dir(tmp.path())
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        assert!(
            String::from_utf8(result.stdout)
                .unwrap()
                .contains("1 passed; 0 failed")
        );
        assert_eq!(restored(&tmp.path().join("Trip.bin.chunks")), b"OLD");
    }
}

#[test]
fn test_public_sub_minimum_chunk_size_rejected() {
    let temp = common::make_temp_dir();
    let input_path = temp.path().join("source.bin");
    std::fs::write(&input_path, b"some content").unwrap();

    // Less than MIN_CHUNK_SIZE (1 MiB)
    let res = split_file(&input_path, temp.path(), MIN_CHUNK_SIZE - 1, None, |_| {});
    match res {
        Err(ChunkerError::InvalidArgument(msg)) => {
            assert!(
                msg.contains("MIN_CHUNK_SIZE") || msg.contains("chunk size"),
                "unexpected message: {msg}"
            );
        }
        other => panic!("expected InvalidArgument, got {other:?}"),
    }

    // Zero chunk size
    let res_zero = split_file(&input_path, temp.path(), 0, None, |_| {});
    assert!(matches!(res_zero, Err(ChunkerError::InvalidArgument(_))));
}

fn rejected_split(input: &Path, output: &Path, size: u64, cancelled: bool) -> ChunkerError {
    let token = Arc::new(AtomicBool::new(cancelled));
    let snapshot = || {
        output
            .try_exists()
            .unwrap()
            .then(|| snapshot_bundle_dir(output))
    };
    let before = snapshot();
    let mut progress = 0;
    let err = split_file(input, output, size, Some(&token), |_| progress += 1).unwrap_err();
    assert_eq!(progress, 0);
    assert_eq!(snapshot(), before);
    err
}

fn assert_cancelled(err: ChunkerError) {
    assert!(matches!(err, ChunkerError::Cancelled), "got {err:?}");
    assert_eq!(err.to_string(), "Operation cancelled by user");
}

#[test]
fn test_public_precancelled_missing_input() {
    let temp = common::make_temp_dir();
    let missing = temp.path().join("missing.bin");
    let output = temp.path().join("out");
    assert_cancelled(rejected_split(&missing, &output, MIN_CHUNK_SIZE, true));
}

#[test]
fn test_public_missing_input_file() {
    let temp = common::make_temp_dir();
    let missing = temp.path().join("missing.bin");
    let expected = std::fs::metadata(&missing).unwrap_err();
    assert_eq!(expected.kind(), ErrorKind::NotFound);

    let err = rejected_split(&missing, &temp.path().join("out"), MIN_CHUNK_SIZE, false);
    let ChunkerError::Io(actual) = &err else {
        panic!("expected missing input I/O error, got {err:?}");
    };
    assert_eq!(actual.kind(), expected.kind());
    assert_eq!(actual.raw_os_error(), expected.raw_os_error());
    assert_eq!(err.to_string(), format!("I/O error: {expected}"));
}

#[test]
fn test_public_bad_size_precedes_unsafe_name_and_cancellation() {
    let temp = common::make_temp_dir();
    let input = temp.path().join("bad?.bin");
    let err = rejected_split(&input, &temp.path().join("out"), MIN_CHUNK_SIZE - 1, true);
    let expected = "chunk size 1048575 is below MIN_CHUNK_SIZE (1048576)";
    assert!(
        matches!(&err, ChunkerError::InvalidArgument(s) if s == expected),
        "got {err:?}"
    );
    assert_eq!(err.to_string(), format!("Invalid argument: {expected}"));
}

#[test]
fn test_public_unsafe_name_precedes_cancellation() {
    let temp = common::make_temp_dir();
    let input = temp.path().join("bad?.bin");
    let err = rejected_split(&input, &temp.path().join("out"), MIN_CHUNK_SIZE, true);
    let expected = "Filename 'bad?.bin' contains illegal or control characters";
    assert!(
        matches!(&err, ChunkerError::InvalidFilename(s) if s == expected),
        "got {err:?}"
    );
    assert_eq!(
        err.to_string(),
        format!("Invalid or unsafe filename: {expected}")
    );
}

fn seed_split_bundle(source: &Path, output: &Path) -> std::path::PathBuf {
    let payload = common::seeded_bytes(42, MIN_CHUNK_SIZE as usize + 17);
    std::fs::write(source, payload).unwrap();
    let bundle = split_file(source, output, MIN_CHUNK_SIZE, None, |_| {})
        .unwrap()
        .bundle_path;
    assert_eq!(bundle, output.join("sample.bin.chunks"));
    assert_eq!(load_manifest(&bundle).unwrap().total_chunks, 2);
    chunker_core::verify_bundle(&bundle, None, |_| {}).unwrap();
    std::fs::write(bundle.join("manifest.json.tmp"), b"stale manifest").unwrap();
    std::fs::write(bundle.join("part-0000.chk.tmp"), b"stale chunk").unwrap();
    std::fs::write(bundle.join("part-9999.chk"), b"extra chunk").unwrap();
    std::fs::write(bundle.join("notes.txt"), b"unrelated").unwrap();
    bundle
}

#[test]
fn test_public_precancelled_preserves_bundle() {
    let temp = common::make_temp_dir();
    let source = temp.path().join("sample.bin");
    let output = temp.path().join("out");
    let bundle = seed_split_bundle(&source, &output);
    let before = snapshot_bundle_dir(&bundle);

    assert_cancelled(rejected_split(&source, &output, MIN_CHUNK_SIZE, true));
    assert!(
        snapshot_bundle_dir(&bundle) == before,
        "bundle changed on cancellation"
    );
    chunker_core::verify_bundle(&bundle, None, |_| {}).unwrap();
    assert_cancelled(rejected_split(
        &source,
        &temp.path().join("absent"),
        MIN_CHUNK_SIZE,
        true,
    ));
}

fn assert_directory_refused(input: &Path, output: &Path) {
    let err = rejected_split(input, output, MIN_CHUNK_SIZE, false);
    let expected = format!("Split input must be a regular file: {}", input.display());
    assert!(
        matches!(&err, ChunkerError::InvalidArgument(s) if s == &expected),
        "got {err:?}"
    );
    assert_eq!(err.to_string(), format!("Invalid argument: {expected}"));
}

#[test]
fn test_public_directory_preserves_bundle() {
    let temp = common::make_temp_dir();
    let output = temp.path().join("out");
    let bundle = seed_split_bundle(&temp.path().join("sample.bin"), &output);
    let before = snapshot_bundle_dir(&bundle);
    let directory = temp.path().join("other").join(".").join("sample.bin");
    std::fs::create_dir_all(&directory).unwrap();

    assert_directory_refused(&directory, &output);
    assert!(
        snapshot_bundle_dir(&bundle) == before,
        "bundle changed on directory refusal"
    );
    chunker_core::verify_bundle(&bundle, None, |_| {}).unwrap();
    assert_directory_refused(&directory, &temp.path().join("absent"));
}

#[cfg(any(unix, windows))]
fn created_link(result: std::io::Result<()>, link: &Path) -> bool {
    match result {
        Ok(()) => {
            assert!(link.symlink_metadata().unwrap().is_symlink());
            true
        }
        Err(err)
            if err.kind() == ErrorKind::Unsupported
                || (cfg!(windows) && err.raw_os_error() == Some(1314)) =>
        {
            use std::io::Write;
            writeln!(
                std::io::stderr().lock(),
                "skipped link {}: {err}",
                link.display()
            )
            .unwrap();
            false
        }
        Err(err) => panic!("could not create link {}: {err}", link.display()),
    }
}

#[cfg(any(unix, windows))]
#[test]
fn test_public_split_follows_file_link() {
    let temp = common::make_temp_dir();
    let target = temp.path().join("target.bin");
    let link = temp.path().join("alias.bin");
    std::fs::write(&target, b"linked data").unwrap();
    #[cfg(unix)]
    let result = std::os::unix::fs::symlink(&target, &link);
    #[cfg(windows)]
    let result = std::os::windows::fs::symlink_file(&target, &link);
    if !created_link(result, &link) {
        return;
    }
    assert!(link.metadata().unwrap().is_file());

    let bundle = split_file(&link, temp.path(), MIN_CHUNK_SIZE, None, |_| {})
        .unwrap()
        .bundle_path;
    assert_eq!(bundle, temp.path().join("alias.bin.chunks"));
    let manifest = load_manifest(&bundle).unwrap();
    assert_eq!(manifest.original_file.name, "alias.bin");
    assert_eq!(
        manifest.original_file.blake3,
        blake3::hash(b"linked data").to_hex().as_str()
    );
    chunker_core::verify_bundle(&bundle, None, |_| {}).unwrap();
}

#[cfg(any(unix, windows))]
#[test]
fn test_public_split_rejects_directory_link() {
    let temp = common::make_temp_dir();
    let target = temp.path().join("folder");
    let link = temp.path().join("alias.bin");
    std::fs::create_dir(&target).unwrap();
    #[cfg(unix)]
    let result = std::os::unix::fs::symlink(&target, &link);
    #[cfg(windows)]
    let result = std::os::windows::fs::symlink_dir(&target, &link);
    if !created_link(result, &link) {
        return;
    }
    assert!(link.metadata().unwrap().is_dir());
    assert_directory_refused(&link, &temp.path().join("out"));
}

#[test]
fn test_seam_zero_chunk_and_buffer_sizes_rejected() {
    let temp = common::make_temp_dir();
    let mut reader = Cursor::new(b"hello world");

    // Zero chunk size
    let res_chunk = split_with_reader_unstable(
        &mut reader,
        "test.bin",
        11,
        0,
        1024,
        temp.path(),
        None,
        |_| {},
    );
    assert!(matches!(res_chunk, Err(ChunkerError::InvalidArgument(_))));

    // Zero buffer size
    let res_buf = split_with_reader_unstable(
        &mut reader,
        "test.bin",
        11,
        1024,
        0,
        temp.path(),
        None,
        |_| {},
    );
    assert!(matches!(res_buf, Err(ChunkerError::InvalidArgument(_))));
}

#[test]
fn test_seam_unsafe_original_filename_rejected() {
    let temp = common::make_temp_dir();
    let mut reader = Cursor::new(b"data");

    for bad_name in &["../escape.bin", "CON", "bad:name", "trailing. ", ""] {
        let res = split_with_reader_unstable(
            &mut reader,
            bad_name,
            4,
            1024,
            1024,
            temp.path(),
            None,
            |_| {},
        );
        assert!(
            matches!(res, Err(ChunkerError::InvalidFilename(_))),
            "expected InvalidFilename for '{bad_name}', got {res:?}"
        );
    }
}

#[test]
fn test_split_creates_nested_output_and_bundle_directory() {
    let temp = common::make_temp_dir();
    let nested_output = temp.path().join("nested").join("deep").join("output");
    let mut reader = Cursor::new(b"sample bytes");

    let summary = split_with_reader_unstable(
        &mut reader,
        "archive.dat",
        12,
        1024,
        1024,
        &nested_output,
        None,
        |_| {},
    )
    .expect("split should create nested output directory");

    assert_eq!(
        summary,
        SplitSummary {
            bundle_path: nested_output.join("archive.dat.chunks"),
            reused_chunks: 0,
        }
    );
    assert!(summary.bundle_path.is_dir());
    assert!(summary.bundle_path.join("manifest.json").is_file());
    assert!(summary.bundle_path.join("part-0000.chk").is_file());
}

#[test]
fn test_startup_removes_stale_manifest_and_stale_tmp_files() {
    let temp = common::make_temp_dir();
    let bundle_dir = temp.path().join("target.iso.chunks");
    std::fs::create_dir_all(&bundle_dir).unwrap();

    // Place stale files
    let stale_manifest = bundle_dir.join("manifest.json");
    std::fs::write(&stale_manifest, b"{ stale json }").unwrap();

    let stale_chunk_tmp = bundle_dir.join("part-0000.chk.tmp");
    std::fs::write(&stale_chunk_tmp, b"stale chunk tmp").unwrap();

    let stale_manifest_tmp = bundle_dir.join("manifest.json.tmp");
    std::fs::write(&stale_manifest_tmp, b"stale manifest tmp").unwrap();

    // Stale tmp with an index the split never writes (split only writes chunk 0)
    let stale_unwritten_tmp = bundle_dir.join("part-0050.chk.tmp");
    std::fs::write(&stale_unwritten_tmp, b"stale unwritten chunk tmp").unwrap();

    let unrelated = bundle_dir.join("notes.txt");
    std::fs::write(&unrelated, b"keep this file").unwrap();

    let mut reader = Cursor::new(b"new fresh data");
    let summary = split_with_reader_unstable(
        &mut reader,
        "target.iso",
        14,
        1024,
        1024,
        temp.path(),
        None,
        |_| {},
    )
    .expect("split should succeed");

    assert_eq!(summary.bundle_path, bundle_dir);
    // Unrelated file is preserved
    assert!(unrelated.is_file());
    assert_eq!(std::fs::read(&unrelated).unwrap(), b"keep this file");

    // Stale tmp files are removed
    assert!(!stale_chunk_tmp.exists());
    assert!(!stale_manifest_tmp.exists());
    assert!(!stale_unwritten_tmp.exists());

    // Manifest is fresh and valid
    let loaded = load_manifest(&bundle_dir).expect("fresh manifest must be valid");
    assert_eq!(loaded.original_file.name, "target.iso");
    assert_eq!(loaded.original_file.size_bytes, 14);
}

fn check_io(err: ChunkerError, kind: ErrorKind, text: String) {
    assert!(
        matches!(&err,ChunkerError::Io(e) if e.kind()==kind),
        "{err:?}"
    );
    assert_eq!(err.to_string(), format!("I/O error: {text}"));
}

fn refused(root: &Path, kind: ErrorKind, text: String) {
    let err = split_with_reader_unstable(
        &mut StrictZeroIoReader,
        "check",
        8,
        4,
        4,
        root,
        None,
        |_| panic!("unexpected progress before refusal"),
    )
    .unwrap_err();
    check_io(err, kind, text);
}

fn check_member(root: &Path, member: &Path) {
    let dir = root.join("check.chunks");
    fs::write(dir.join("manifest.json.tmp"), b"sentinel").unwrap();
    let before = snapshot_bundle_dir(&dir);
    refused(
        root,
        ErrorKind::InvalidData,
        format!(
            "Split bundle member must be a regular file: {}",
            member.display()
        ),
    );
    assert_eq!(snapshot_bundle_dir(&dir), before);
}

#[test]
fn directories_refused_before_cleanup() {
    for name in ["manifest.json", "part-0001.chk", "part-10000.chk"] {
        let temp = common::make_temp_dir();
        let member = temp.path().join("check.chunks").join(name);
        fs::create_dir_all(&member).unwrap();
        fs::write(member.join("keep"), b"untouched").unwrap();
        check_member(temp.path(), &member);
        assert_eq!(read_file_content(&member.join("keep")), b"untouched");
    }
}

#[test]
fn fresh_stale_temps_only() {
    let temp = common::make_temp_dir();
    let dir = temp.path().join("check.chunks");
    fs::create_dir(&dir).unwrap();
    for name in ["part-00009.chk", "part-9.chk.tmp", "notes"] {
        fs::write(dir.join(name), b"keep").unwrap();
    }
    let mut expected = snapshot_bundle_dir(&dir);
    for name in [
        "manifest.json.tmp",
        "part-0000.chk.tmp",
        "part-10000.chk.tmp",
    ] {
        fs::write(dir.join(name), b"stale").unwrap();
    }
    let token = Arc::new(AtomicBool::new(false));
    let mut reader = common::BoundedReader::new(Cursor::new(b"abcdefgh"), 1);
    let err = split_with_reader_unstable(
        &mut reader,
        "check",
        8,
        4,
        4,
        temp.path(),
        Some(&token),
        |e| {
            assert_eq!(e.bytes_processed, 4);
            token.store(true, Ordering::Relaxed);
        },
    )
    .unwrap_err();
    assert_cancelled(err);
    expected.insert(
        "part-0000.chk".into(),
        BundleEntrySnapshot::File(b"abcd".to_vec()),
    );
    assert_eq!(snapshot_bundle_dir(&dir), expected);
}

fn resolves(path: &Path) -> bool {
    match path.symlink_metadata() {
        Ok(_) => true,
        Err(e) if e.kind() == ErrorKind::NotFound => false,
        Err(e) => panic!("lookup failed: {e}"),
    }
}

#[test]
fn member_case_uses_actual_directory_lookup() {
    for name in ["manifest.json", "part-0001.chk", "part-10000.chk"] {
        for mixed in [false, true] {
            let temp = common::make_temp_dir();
            let dir = temp.path().join("check.chunks");
            fs::create_dir(&dir).unwrap();
            let alias = dir.join(name.to_ascii_uppercase());
            let canonical = dir.join(name);
            fs::write(&alias, b"other").unwrap();
            if mixed {
                fs::write(dir.join("part-0000.chk"), b"abcd").unwrap();
            }
            fs::write(dir.join("manifest.json.tmp"), b"stale").unwrap();
            let before = snapshot_bundle_dir(&dir);
            if resolves(&canonical) {
                refused(
                    temp.path(),
                    ErrorKind::AlreadyExists,
                    format!(
                        "Split bundle filename conflicts with an existing entry: {}",
                        canonical.display()
                    ),
                );
                assert_eq!(snapshot_bundle_dir(&dir), before);
                fs::remove_file(&alias).unwrap();
                fs::create_dir(&alias).unwrap();
                check_member(temp.path(), &canonical);
            } else {
                if mixed {
                    fs::hard_link(&alias, &canonical).unwrap();
                }
                let mut reader = common::BoundedReader::new(Cursor::new(b"abcdefgh"), 5);
                let result = split_with_reader_unstable(
                    &mut reader,
                    "check",
                    8,
                    4,
                    4,
                    temp.path(),
                    None,
                    |_| {},
                )
                .unwrap();
                assert_eq!(result.reused_chunks, usize::from(mixed));
                assert_eq!(read_file_content(&alias), b"other");
                chunker_core::verify_bundle(&dir, None, |_| {}).unwrap();
            }
        }
    }
}

#[cfg(any(unix, windows))]
fn link(target: &Path, path: &Path, directory: bool) -> bool {
    #[cfg(unix)]
    let result = {
        let _ = directory;
        std::os::unix::fs::symlink(target, path)
    };
    #[cfg(windows)]
    let result = if directory {
        std::os::windows::fs::symlink_dir(target, path)
    } else {
        std::os::windows::fs::symlink_file(target, path)
    };
    created_link(result, path)
}

#[cfg(any(unix, windows))]
#[test]
fn linked_roots_members_and_surplus() {
    for name in ["", "manifest.json", "part-0000.chk", "part-10000.chk"] {
        for broken in [false, true] {
            let temp = common::make_temp_dir();
            let outside = temp.path().join("outside");
            let dir = temp.path().join("check.chunks");
            let root = name.is_empty();
            let path = if root {
                dir.clone()
            } else {
                fs::create_dir(&dir).unwrap();
                dir.join(name)
            };
            if !broken {
                if root {
                    fs::create_dir(&outside).unwrap();
                    fs::write(outside.join("manifest.json.tmp"), b"keep").unwrap();
                } else {
                    fs::write(&outside, b"keep").unwrap();
                }
            }
            if !link(&outside, &path, root) {
                return;
            }
            let target = fs::read_link(&path).unwrap();
            if root {
                refused(
                    temp.path(),
                    ErrorKind::InvalidData,
                    format!(
                        "Split bundle directory must not be a link: {}",
                        dir.display()
                    ),
                );
            } else {
                check_member(temp.path(), &path);
            }
            assert_eq!(fs::read_link(&path).unwrap(), target);
            if broken {
                assert!(!resolves(&outside));
            } else if root {
                assert_eq!(snapshot_bundle_dir(&outside).len(), 1);
                assert_eq!(
                    read_file_content(&outside.join("manifest.json.tmp")),
                    b"keep"
                );
            } else {
                assert_eq!(read_file_content(&outside), b"keep");
            }
        }
    }
}

#[cfg(windows)]
#[test]
fn junction_root_and_members() {
    for name in ["", "manifest.json", "part-0000.chk", "part-10000.chk"] {
        let temp = common::make_temp_dir();
        let dir = temp.path().join("check.chunks");
        let outside = temp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("manifest.json.tmp"), b"keep").unwrap();
        let path = if name.is_empty() {
            dir.clone()
        } else {
            fs::create_dir(&dir).unwrap();
            dir.join(name)
        };
        let result = std::process::Command::new("cmd")
            .args(["/D", "/C", "mklink", "/J"])
            .arg(&path)
            .arg(&outside)
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        let target = fs::read_link(&path).unwrap();
        if name.is_empty() {
            refused(
                temp.path(),
                ErrorKind::InvalidData,
                format!(
                    "Split bundle directory must not be a link: {}",
                    dir.display()
                ),
            );
        } else {
            check_member(temp.path(), &path);
        }
        assert_eq!(fs::read_link(&path).unwrap(), target);
        assert_eq!(snapshot_bundle_dir(&outside).len(), 1);
        assert_eq!(
            read_file_content(&outside.join("manifest.json.tmp")),
            b"keep"
        );
    }
}

#[cfg(any(unix, windows))]
#[test]
fn linked_selected_parent_and_unused_temp() {
    let temp = common::make_temp_dir();
    let out = temp.path().join("output");
    let parent = temp.path().join("parent");
    let dir = out.join("check.chunks");
    fs::create_dir_all(&dir).unwrap();
    if !link(&out, &parent, true) {
        return;
    }
    let target = temp.path().join("external");
    fs::write(&target, b"keep").unwrap();
    let unused = dir.join("part-0000.chk.tmp");
    if !link(&target, &unused, false) {
        return;
    }
    let original = fs::read_link(&unused).unwrap();
    fs::write(dir.join("part-0000.chk"), b"abcd").unwrap();
    let mut reader = common::BoundedReader::new(Cursor::new(b"abcd"), 2);
    let result =
        split_with_reader_unstable(&mut reader, "check", 4, 4, 4, &parent, None, |_| {}).unwrap();
    assert_eq!(result.reused_chunks, 1);
    assert_eq!(result.bundle_path, parent.join("check.chunks"));
    chunker_core::verify_bundle(&dir, None, |_| {}).unwrap();
    assert_eq!(fs::read_link(&unused).unwrap(), original);
    assert_eq!(read_file_content(&target), b"keep");
}

#[test]
fn replacement_root_temp_occupants() {
    for name in ["part-0001.chk.tmp", "manifest.json.tmp"] {
        for kind in ["regular", "directory", "alias", "link"] {
            let temp = common::make_temp_dir();
            let dir = temp.path().join("check.chunks");
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join("part-0000.chk"), b"abcd").unwrap();
            fs::write(dir.join("manifest.json"), b"old").unwrap();
            let path = dir.join(name);
            let target = temp.path().join("external");
            fs::write(&target, b"keep").unwrap();
            let mut expected = snapshot_bundle_dir(&dir);
            let occupied = if kind == "alias" {
                dir.join(name.to_ascii_uppercase())
            } else {
                path.clone()
            };
            let mut reader = common::BoundedReader::new(Cursor::new(b"abcdefgh"), 3);
            let mut progress = vec![];
            let mut skipped = false;
            let result =
                split_with_reader_unstable(&mut reader, "check", 8, 4, 4, temp.path(), None, |e| {
                    progress.push(e.bytes_processed);
                    if e.bytes_processed != 4 {
                        return;
                    }
                    match kind {
                        "directory" => fs::create_dir(&occupied).unwrap(),
                        "link" => {
                            #[cfg(any(unix, windows))]
                            {
                                skipped = !link(&target, &occupied, false);
                            }
                            #[cfg(not(any(unix, windows)))]
                            {
                                skipped = true;
                            }
                        }
                        _ => fs::write(&occupied, b"foreign").unwrap(),
                    }
                    let occupant = match kind {
                        "directory" => BundleEntrySnapshot::Dir,
                        "link" => BundleEntrySnapshot::Other,
                        _ => BundleEntrySnapshot::File(b"foreign".to_vec()),
                    };
                    expected.insert(
                        occupied.file_name().unwrap().to_str().unwrap().into(),
                        occupant,
                    );
                });
            if skipped {
                continue;
            }
            let manifest = name.starts_with("manifest");
            if kind == "alias" && !resolves(&path) {
                result.unwrap();
                assert_eq!(read_file_content(&occupied), b"foreign");
                chunker_core::verify_bundle(&dir, None, |_| {}).unwrap();
                continue;
            }
            if kind == "regular" || kind == "alias" {
                check_io(
                    result.unwrap_err(),
                    ErrorKind::AlreadyExists,
                    format!(
                        "Temporary file already exists: {}. If it is a leftover from an earlier run, remove it and retry.",
                        path.display()
                    ),
                );
            } else {
                check_io(
                    result.unwrap_err(),
                    ErrorKind::InvalidData,
                    format!(
                        "Split temporary path is not a regular file: {}",
                        path.display()
                    ),
                );
            }
            assert_eq!(progress, if manifest { vec![4, 8] } else { vec![4] });
            assert_eq!(reader.calls(), if manifest { 3 } else { 2 });
            assert_eq!(snapshot_bundle_dir(&dir), expected);
            if kind == "link" {
                assert_eq!(fs::read_link(&path).unwrap(), target);
            }
            assert_eq!(read_file_content(&target), b"keep");
        }
    }
}

#[cfg(any(unix, windows))]
#[test]
fn old_stage_link_is_never_adopted() {
    let temp = common::make_temp_dir();
    let dir = temp.path().join("check.chunks");
    let outside = temp.path().join("other");
    fs::create_dir(&dir).unwrap();
    fs::create_dir(&outside).unwrap();
    fs::write(dir.join("manifest.json"), b"old").unwrap();
    fs::write(outside.join("keep"), b"foreign").unwrap();
    let old = dir.join(format!(".chunker-stage-{}-0", std::process::id()));
    if !link(&outside, &old, true) {
        return;
    }
    let target = fs::read_link(&old).unwrap();
    let before = snapshot_bundle_dir(&outside);
    let mut reader = common::BoundedReader::new(Cursor::new(b"abcd"), 2);
    split_with_reader_unstable(&mut reader, "check", 4, 4, 4, temp.path(), None, |_| {
        assert_eq!(snapshot_bundle_dir(&outside), before);
        assert!(
            dir.join(format!(".chunker-stage-{}-1", std::process::id()))
                .is_dir()
        );
    })
    .unwrap();
    assert_eq!(fs::read_link(&old).unwrap(), target);
    assert_eq!(snapshot_bundle_dir(&outside), before);
    assert_eq!(snapshot_bundle_dir(&dir).len(), 3);
    chunker_core::verify_bundle(&dir, None, |_| {}).unwrap();
}

#[test]
fn test_zero_byte_file_success() {
    let temp = common::make_temp_dir();
    let mut reader = Cursor::new(Vec::<u8>::new());
    let mut events: Vec<ProgressEvent> = Vec::new();

    let summary = split_with_reader_unstable(
        &mut reader,
        "empty.txt",
        0,
        1024,
        1024,
        temp.path(),
        None,
        |ev| events.push(ev),
    )
    .expect("zero-byte split should succeed");

    assert_eq!(summary.reused_chunks, 0);
    assert_eq!(summary.bundle_path, temp.path().join("empty.txt.chunks"));
    assert!(
        events.is_empty(),
        "zero-byte file must emit 0 progress events"
    );

    let manifest = load_manifest(&summary.bundle_path).expect("manifest must be valid");
    assert_eq!(manifest.original_file.name, "empty.txt");
    assert_eq!(manifest.original_file.size_bytes, 0);
    assert_eq!(
        manifest.original_file.blake3,
        blake3::hash(b"").to_hex().as_str()
    );
    assert_eq!(manifest.total_chunks, 0);
    assert!(manifest.chunks.is_empty());
    validate_manifest(&manifest).expect("manifest must pass validation");

    // Check no chunk files or temporary files exist
    let entries: Vec<_> = std::fs::read_dir(&summary.bundle_path)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    assert_eq!(entries, vec!["manifest.json"]);
}

#[test]
fn test_boundary_sweep() {
    let buffer_size = 8usize;
    let chunk_sizes = [7u64, 8, 9];

    for &chunk_size in &chunk_sizes {
        let lengths = [
            0u64,
            1,
            chunk_size - 1,
            chunk_size,
            chunk_size + 1,
            2 * chunk_size,
            2 * chunk_size + 1,
        ];

        for &len in &lengths {
            let temp = common::make_temp_dir();
            let source_bytes = common::seeded_bytes(len ^ chunk_size, len as usize);
            let mut reader = Cursor::new(source_bytes.clone());
            let mut events: Vec<ProgressEvent> = Vec::new();

            let summary = split_with_reader_unstable(
                &mut reader,
                "data.bin",
                len,
                chunk_size,
                buffer_size,
                temp.path(),
                None,
                |ev| events.push(ev),
            )
            .unwrap_or_else(|e| {
                panic!("boundary split failed for chunk_size={chunk_size}, len={len}: {e}")
            });

            assert_eq!(summary.reused_chunks, 0);
            let bundle_dir = summary.bundle_path;

            // Independently derive expectations using source.chunks(chunk_size)
            let expected_chunks: Vec<&[u8]> = if source_bytes.is_empty() {
                Vec::new()
            } else {
                source_bytes.chunks(chunk_size as usize).collect()
            };
            let expected_total_chunks = expected_chunks.len();
            let expected_master_hash = blake3::hash(&source_bytes).to_hex().to_string();

            // Verify manifest
            let manifest = load_manifest(&bundle_dir).unwrap_or_else(|e| {
                panic!("failed to load manifest for chunk_size={chunk_size}, len={len}: {e}")
            });
            assert_eq!(manifest.total_chunks, expected_total_chunks);
            assert_eq!(manifest.original_file.size_bytes, len);
            assert_eq!(manifest.original_file.blake3, expected_master_hash);
            validate_manifest(&manifest).unwrap();

            // Verify chunks on disk and compare bytes and hash directly
            for (i, &expected_slice) in expected_chunks.iter().enumerate() {
                let chunk_path = bundle_dir.join(format!("part-{:04}.chk", i));
                assert!(
                    chunk_path.exists(),
                    "missing chunk {i} for chunk_size={chunk_size}, len={len}"
                );
                let chunk_bytes = std::fs::read(&chunk_path).unwrap();
                assert_eq!(
                    chunk_bytes.as_slice(),
                    expected_slice,
                    "chunk {i} bytes mismatch for chunk_size={chunk_size}, len={len}"
                );
                let expected_hash = blake3::hash(expected_slice).to_hex().to_string();
                assert_eq!(
                    manifest.chunks[i].blake3, expected_hash,
                    "manifest chunk {i} hash mismatch"
                );
                assert_eq!(
                    blake3::hash(&chunk_bytes).to_hex().as_str(),
                    manifest.chunks[i].blake3,
                    "disk chunk {i} hash mismatch"
                );
            }

            // Assert number of .chk files on disk equals manifest count
            let disk_chk_count = std::fs::read_dir(&bundle_dir)
                .unwrap()
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().ends_with(".chk"))
                .count();
            assert_eq!(
                disk_chk_count, manifest.total_chunks,
                "disk .chk file count mismatch for chunk_size={chunk_size}, len={len}"
            );

            // Verify no leftover .tmp files
            for entry in std::fs::read_dir(&bundle_dir).unwrap().flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                assert!(
                    !name.ends_with(".tmp"),
                    "found temporary file {name} in bundle"
                );
            }

            // Verify progress events
            if len == 0 {
                assert!(events.is_empty());
            } else {
                assert!(!events.is_empty());
                for w in events.windows(2) {
                    assert!(
                        w[1].bytes_processed >= w[0].bytes_processed,
                        "progress counter decreased: {} -> {}",
                        w[0].bytes_processed,
                        w[1].bytes_processed
                    );
                }
                let last = events.last().unwrap();
                assert_eq!(last.bytes_processed, len);
                assert_eq!(last.current_chunk, expected_total_chunks - 1);
                assert_eq!(last.total_chunks, expected_total_chunks);
                for ev in &events {
                    assert!(ev.current_chunk < expected_total_chunks);
                    assert_eq!(ev.total_chunks, expected_total_chunks);
                }
            }
        }
    }
}

#[test]
fn test_read_spanning_several_chunks_with_large_buffer() {
    let temp = common::make_temp_dir();
    let buffer_size = 70usize;
    let chunk_size = 30u64;
    let total_bytes = 150u64; // Exactly 5 chunks of 30 bytes; buffer of 70 spans >2 chunks per read

    let data = common::seeded_bytes(42, total_bytes as usize);
    let mut reader = Cursor::new(data.clone());
    let mut events: Vec<ProgressEvent> = Vec::new();

    let summary = split_with_reader_unstable(
        &mut reader,
        "multi.bin",
        total_bytes,
        chunk_size,
        buffer_size,
        temp.path(),
        None,
        |ev| events.push(ev),
    )
    .expect("split spanning several chunks must succeed");

    assert_eq!(summary.reused_chunks, 0);
    let manifest = load_manifest(&summary.bundle_path).unwrap();
    assert_eq!(manifest.total_chunks, 5);

    // Verify exactly 5 chunks exist and no part-0005.chk
    for i in 0..5 {
        let chunk_path = summary.bundle_path.join(format!("part-{:04}.chk", i));
        assert!(chunk_path.is_file());
        assert_eq!(chunk_path.metadata().unwrap().len(), 30);
    }
    assert!(!summary.bundle_path.join("part-0005.chk").exists());

    // Verify progress events:
    // current_chunk is the chunk holding the last byte of each read,
    // bytes_processed never decreases, and the final event is correct.
    assert!(!events.is_empty());
    for w in events.windows(2) {
        assert!(
            w[1].bytes_processed >= w[0].bytes_processed,
            "bytes_processed decreased: {} -> {}",
            w[0].bytes_processed,
            w[1].bytes_processed
        );
    }
    for ev in &events {
        let expected_chunk = ((ev.bytes_processed - 1) / chunk_size) as usize;
        assert_eq!(
            ev.current_chunk, expected_chunk,
            "current_chunk {} does not match chunk holding last byte of read ({})",
            ev.current_chunk, expected_chunk
        );
        assert!(
            ev.current_chunk < ev.total_chunks,
            "current_chunk {} must be < total_chunks {}",
            ev.current_chunk,
            ev.total_chunks
        );
        assert_eq!(ev.total_chunks, 5);
        assert_eq!(ev.total_bytes, total_bytes);
    }
    let final_ev = events.last().unwrap();
    assert_eq!(final_ev.bytes_processed, total_bytes);
    assert_eq!(final_ev.current_chunk, 4);
    assert_eq!(final_ev.total_chunks, 5);
    assert_eq!(final_ev.total_bytes, total_bytes);
}

#[test]
fn test_progress_reporting_exact_boundaries() {
    let temp = common::make_temp_dir();
    let chunk_size = 100u64;
    let buffer_size = 50usize;
    let total_bytes = 300u64; // 3 chunks

    let data = common::seeded_bytes(999, total_bytes as usize);
    let mut reader = Cursor::new(data);
    let mut events: Vec<ProgressEvent> = Vec::new();

    split_with_reader_unstable(
        &mut reader,
        "boundary_progress.bin",
        total_bytes,
        chunk_size,
        buffer_size,
        temp.path(),
        None,
        |ev| events.push(ev),
    )
    .expect("split should succeed");

    assert_eq!(events.len(), 6); // 300 / 50 = 6 iterations
    for ev in &events {
        assert!(
            ev.current_chunk < 3,
            "current_chunk {} must be < total_chunks 3",
            ev.current_chunk
        );
    }
    // At byte 100 (iteration index 1), chunk 0 was just finished
    assert_eq!(events[1].bytes_processed, 100);
    assert_eq!(events[1].current_chunk, 0);

    // At byte 200 (iteration index 3), chunk 1 was just finished
    assert_eq!(events[3].bytes_processed, 200);
    assert_eq!(events[3].current_chunk, 1);

    // Final event finishes at 300 with index 2
    let final_ev = events.last().unwrap();
    assert_eq!(final_ev.bytes_processed, 300);
    assert_eq!(final_ev.current_chunk, 2);
    assert_eq!(final_ev.total_chunks, 3);
}

#[test]
fn test_real_buffer_boundary_case() {
    let temp = common::make_temp_dir();
    let chunk_size = 1_048_577u64; // 1 MiB + 1 byte
    let buffer_size = BUFFER_SIZE; // 1 MiB = 1_048_576 bytes
    let total_bytes = 2 * chunk_size + 512; // > 2 chunks

    let data = common::seeded_bytes(777, total_bytes as usize);
    let mut reader = Cursor::new(data.clone());

    let summary = split_with_reader_unstable(
        &mut reader,
        "large_boundary.bin",
        total_bytes,
        chunk_size,
        buffer_size,
        temp.path(),
        None,
        |_| {},
    )
    .expect("real buffer boundary split should succeed");

    assert_eq!(summary.reused_chunks, 0);
    let manifest = load_manifest(&summary.bundle_path).unwrap();
    assert_eq!(manifest.total_chunks, 3);
    assert_eq!(manifest.chunks[0].size_bytes, 1_048_577);
    assert_eq!(manifest.chunks[1].size_bytes, 1_048_577);
    assert_eq!(manifest.chunks[2].size_bytes, 512);

    let expected_master_hash = blake3::hash(&data).to_hex().to_string();
    assert_eq!(manifest.original_file.blake3, expected_master_hash);
    validate_manifest(&manifest).unwrap();

    // Compare on-disk chunk bytes and per-chunk hashes
    let chunk0_bytes = std::fs::read(summary.bundle_path.join("part-0000.chk")).unwrap();
    assert_eq!(chunk0_bytes.as_slice(), &data[..1_048_577]);
    assert_eq!(
        manifest.chunks[0].blake3,
        blake3::hash(&chunk0_bytes).to_hex().as_str()
    );

    let chunk1_bytes = std::fs::read(summary.bundle_path.join("part-0001.chk")).unwrap();
    assert_eq!(chunk1_bytes.as_slice(), &data[1_048_577..2 * 1_048_577]);
    assert_eq!(
        manifest.chunks[1].blake3,
        blake3::hash(&chunk1_bytes).to_hex().as_str()
    );

    let chunk2_bytes = std::fs::read(summary.bundle_path.join("part-0002.chk")).unwrap();
    assert_eq!(chunk2_bytes.as_slice(), &data[2 * 1_048_577..]);
    assert_eq!(
        manifest.chunks[2].blake3,
        blake3::hash(&chunk2_bytes).to_hex().as_str()
    );
}

#[test]
fn test_resplit_larger_then_smaller_removes_surplus_orphan_chunks() {
    let temp = common::make_temp_dir();
    let chunk_size = 100u64;
    let buffer_size = 50usize;

    // First split: 300 bytes (3 chunks: part-0000, part-0001, part-0002)
    let data_large = common::seeded_bytes(1, 300);
    let mut reader_large = Cursor::new(data_large);
    let summary1 = split_with_reader_unstable(
        &mut reader_large,
        "resplit.bin",
        300,
        chunk_size,
        buffer_size,
        temp.path(),
        None,
        |_| {},
    )
    .unwrap();

    let bundle_dir = summary1.bundle_path;
    assert!(bundle_dir.join("part-0000.chk").exists());
    assert!(bundle_dir.join("part-0001.chk").exists());
    assert!(bundle_dir.join("part-0002.chk").exists());

    // Second split: 50 bytes (1 chunk) under same name and output dir
    let data_small = common::seeded_bytes(2, 50);
    let mut reader_small = Cursor::new(data_small.clone());
    let summary2 = split_with_reader_unstable(
        &mut reader_small,
        "resplit.bin",
        50,
        chunk_size,
        buffer_size,
        temp.path(),
        None,
        |_| {},
    )
    .unwrap();

    assert_eq!(summary2.bundle_path, bundle_dir);
    assert_eq!(summary2.reused_chunks, 0);

    // Surplus chunks must be deleted
    assert!(bundle_dir.join("part-0000.chk").exists());
    assert_eq!(
        std::fs::read(bundle_dir.join("part-0000.chk")).unwrap(),
        data_small
    );
    assert!(
        !bundle_dir.join("part-0001.chk").exists(),
        "part-0001.chk should have been removed as orphan"
    );
    assert!(
        !bundle_dir.join("part-0002.chk").exists(),
        "part-0002.chk should have been removed as orphan"
    );

    let manifest = load_manifest(&bundle_dir).unwrap();
    assert_eq!(manifest.total_chunks, 1);
    assert_eq!(manifest.original_file.size_bytes, 50);
    validate_manifest(&manifest).unwrap();
}

#[test]
fn test_early_eof_returns_unexpected_eof_and_cleans_tmp() {
    let temp = common::make_temp_dir();
    let chunk_size = 50u64;
    let buffer_size = 50usize;
    let expected_size = 150u64; // Expects 3 chunks of 50 bytes

    // Source only yields 75 bytes (completes chunk 0, partially fills chunk 1, then ends)
    let data = common::seeded_bytes(101, 75);
    let mut reader = common::EarlyEofReader::new(data);

    let res = split_with_reader_unstable(
        &mut reader,
        "early_eof.bin",
        expected_size,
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
        other => panic!("expected ChunkerError::Io(UnexpectedEof), got {other:?}"),
    }

    let bundle_dir = temp.path().join("early_eof.bin.chunks");
    // Completed chunk 0 must remain
    assert!(bundle_dir.join("part-0000.chk").is_file());
    assert_eq!(
        bundle_dir.join("part-0000.chk").metadata().unwrap().len(),
        50
    );

    // Incomplete chunk 1 must not exist, and no active .tmp files must remain
    assert!(!bundle_dir.join("part-0001.chk").exists());
    assert!(!bundle_dir.join("part-0001.chk.tmp").exists());
    assert!(!bundle_dir.join("manifest.json").exists());

    for entry in std::fs::read_dir(&bundle_dir).unwrap().flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        assert!(
            !name.ends_with(".tmp"),
            "found temporary file {name} after early EOF"
        );
    }
}

#[test]
fn test_growth_returns_invalid_data_and_crossing_read_not_written() {
    let temp = common::make_temp_dir();
    let chunk_size = 50u64;
    let buffer_size = 50usize;
    let expected_size = 80u64; // Chunk 0 is 50, Chunk 1 would be 30

    // Source file actually has 110 bytes (grew by 30 bytes)
    // First read: 50 bytes (chunk 0 is completed)
    // Second read: 50 bytes (crosses from 50 to 100 > expected_size 80)
    let data = common::seeded_bytes(202, 110);
    let mut reader = common::GrowingReader::new(data);

    let res = split_with_reader_unstable(
        &mut reader,
        "grown.bin",
        expected_size,
        chunk_size,
        buffer_size,
        temp.path(),
        None,
        |_| {},
    );

    match res {
        Err(ChunkerError::Io(err)) => {
            assert_eq!(err.kind(), ErrorKind::InvalidData);
        }
        other => panic!("expected ChunkerError::Io(InvalidData), got {other:?}"),
    }

    let bundle_dir = temp.path().join("grown.bin.chunks");
    // Completed chunk 0 must remain
    assert!(bundle_dir.join("part-0000.chk").is_file());
    assert_eq!(
        bundle_dir.join("part-0000.chk").metadata().unwrap().len(),
        50
    );

    // The crossing read must NOT have been written to disk
    assert!(!bundle_dir.join("part-0001.chk").exists());
    assert!(!bundle_dir.join("part-0001.chk.tmp").exists());
    assert!(!bundle_dir.join("manifest.json").exists());
}

#[test]
fn test_interrupted_reads_retry_and_succeed() {
    let temp = common::make_temp_dir();
    let chunk_size = 50u64;
    let buffer_size = 50usize;
    let total_bytes = 200u64; // 4 chunks of 50 bytes

    let data = common::seeded_bytes(303, total_bytes as usize);
    let mut reader = common::InterruptingReader::new(data, 10);

    let summary = split_with_reader_unstable(
        &mut reader,
        "interrupted.bin",
        total_bytes,
        chunk_size,
        buffer_size,
        temp.path(),
        None,
        |_| {},
    )
    .expect("split must retry on Interrupted and succeed");

    assert_eq!(reader.total_interrupts_injected, 10);
    assert_eq!(summary.reused_chunks, 0);

    let manifest = load_manifest(&summary.bundle_path).unwrap();
    assert_eq!(manifest.total_chunks, 4);
    validate_manifest(&manifest).unwrap();
}

#[test]
fn test_cancellation_a_callback_sets_token_after_chunk_finishes() {
    let temp = common::make_temp_dir();
    let chunk_size = 50u64;
    let buffer_size = 50usize;
    let total_bytes = 150u64; // 3 chunks

    let data = common::seeded_bytes(404, total_bytes as usize);
    let mut reader = Cursor::new(data);
    let token = Arc::new(AtomicBool::new(false));
    let token_clone = token.clone();

    let res = split_with_reader_unstable(
        &mut reader,
        "cancel_a.bin",
        total_bytes,
        chunk_size,
        buffer_size,
        temp.path(),
        Some(&token),
        move |ev| {
            if ev.bytes_processed == 50 {
                // Chunk 0 just finished, request cancellation
                token_clone.store(true, Ordering::Relaxed);
            }
        },
    );

    assert!(
        matches!(res, Err(ChunkerError::Cancelled)),
        "expected Cancelled, got {res:?}"
    );

    let bundle_dir = temp.path().join("cancel_a.bin.chunks");
    // Completed chunk 0 is retained
    assert!(bundle_dir.join("part-0000.chk").is_file());
    assert_eq!(
        bundle_dir.join("part-0000.chk").metadata().unwrap().len(),
        50
    );

    // Later chunks do not exist
    assert!(!bundle_dir.join("part-0001.chk").exists());
    assert!(!bundle_dir.join("part-0002.chk").exists());
    assert!(!bundle_dir.join("manifest.json").exists());

    // No .tmp files left behind
    for entry in std::fs::read_dir(&bundle_dir).unwrap().flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        assert!(
            !name.ends_with(".tmp"),
            "found temporary file {name} after cancellation"
        );
    }
}

#[test]
fn test_cancellation_mid_chunk_cleans_partial_tmp_and_preserves_earlier_chunks() {
    let temp = common::make_temp_dir();
    let chunk_size = 100u64;
    let buffer_size = 25usize; // Smaller than chunk size
    let total_bytes = 250u64; // Chunk 0 (100), Chunk 1 (100), Chunk 2 (50)

    let data = common::seeded_bytes(404, total_bytes as usize);
    let mut reader = Cursor::new(data);
    let token = Arc::new(AtomicBool::new(false));
    let token_clone = token.clone();

    let res = split_with_reader_unstable(
        &mut reader,
        "cancel_mid.bin",
        total_bytes,
        chunk_size,
        buffer_size,
        temp.path(),
        Some(&token),
        move |ev| {
            // Cancel when bytes_processed is 125: chunk 0 is finished (100 bytes),
            // and chunk 1 is in progress with 25 bytes in part-0001.chk.tmp.
            if ev.bytes_processed == 125 {
                token_clone.store(true, Ordering::Relaxed);
            }
        },
    );

    assert!(
        matches!(res, Err(ChunkerError::Cancelled)),
        "expected Cancelled on mid-chunk progress, got {res:?}"
    );

    let bundle_dir = temp.path().join("cancel_mid.bin.chunks");

    // Earlier finished chunk 0 is kept
    assert!(bundle_dir.join("part-0000.chk").is_file());
    assert_eq!(
        bundle_dir.join("part-0000.chk").metadata().unwrap().len(),
        100
    );

    // Partial chunk 1 was not renamed
    assert!(!bundle_dir.join("part-0001.chk").exists());
    assert!(!bundle_dir.join("part-0002.chk").exists());

    // No manifest was written
    assert!(!bundle_dir.join("manifest.json").exists());

    // Partial part-0001.chk.tmp must have been cleaned up by TmpFileGuard
    for entry in std::fs::read_dir(&bundle_dir).unwrap().flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        assert!(
            !name.ends_with(".tmp"),
            "found temporary file {name} after mid-chunk cancellation"
        );
    }
}

#[test]
fn test_cancellation_b_callback_sets_token_on_final_progress_event() {
    let temp = common::make_temp_dir();
    let chunk_size = 50u64;
    let buffer_size = 50usize;
    let total_bytes = 100u64; // 2 chunks

    let data = common::seeded_bytes(505, total_bytes as usize);
    let mut reader = Cursor::new(data);
    let token = Arc::new(AtomicBool::new(false));
    let token_clone = token.clone();

    let res = split_with_reader_unstable(
        &mut reader,
        "cancel_b.bin",
        total_bytes,
        chunk_size,
        buffer_size,
        temp.path(),
        Some(&token),
        move |ev| {
            if ev.bytes_processed == 100 {
                // Final progress event, set cancellation token
                token_clone.store(true, Ordering::Relaxed);
            }
        },
    );

    assert!(
        matches!(res, Err(ChunkerError::Cancelled)),
        "expected Cancelled on final progress callback, got {res:?}"
    );

    let bundle_dir = temp.path().join("cancel_b.bin.chunks");
    // Both completed chunks are retained
    assert!(bundle_dir.join("part-0000.chk").is_file());
    assert_eq!(
        bundle_dir.join("part-0000.chk").metadata().unwrap().len(),
        50
    );
    assert!(bundle_dir.join("part-0001.chk").is_file());
    assert_eq!(
        bundle_dir.join("part-0001.chk").metadata().unwrap().len(),
        50
    );

    // No manifest was written!
    assert!(!bundle_dir.join("manifest.json").exists());

    // No .tmp files
    for entry in std::fs::read_dir(&bundle_dir).unwrap().flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        assert!(
            !name.ends_with(".tmp"),
            "found temporary file {name} after cancellation"
        );
    }
}

#[test]
fn test_cancellation_c_token_set_after_return_ok() {
    let temp = common::make_temp_dir();
    let chunk_size = 50u64;
    let buffer_size = 50usize;
    let total_bytes = 100u64;

    let data = common::seeded_bytes(606, total_bytes as usize);
    let mut reader = Cursor::new(data);
    let token = Arc::new(AtomicBool::new(false));

    let summary = split_with_reader_unstable(
        &mut reader,
        "cancel_c.bin",
        total_bytes,
        chunk_size,
        buffer_size,
        temp.path(),
        Some(&token),
        |_| {},
    )
    .expect("split should complete with Ok");

    // Token set AFTER split returns Ok
    token.store(true, Ordering::Relaxed);

    // Bundle and manifest remain intact and valid
    assert!(summary.bundle_path.join("part-0000.chk").is_file());
    assert!(summary.bundle_path.join("part-0001.chk").is_file());
    assert!(summary.bundle_path.join("manifest.json").is_file());

    let manifest = load_manifest(&summary.bundle_path).expect("manifest must be valid");
    assert_eq!(manifest.total_chunks, 2);
    validate_manifest(&manifest).expect("manifest must pass validation");
}

#[test]
fn test_precancelled_zero_byte_input() {
    let temp = common::make_temp_dir();
    let mut reader = Cursor::new(Vec::<u8>::new());
    let token = Arc::new(AtomicBool::new(true)); // Already set

    let res = split_with_reader_unstable(
        &mut reader,
        "precancelled_empty.txt",
        0,
        1024,
        1024,
        temp.path(),
        Some(&token),
        |_| {},
    );

    assert!(
        matches!(res, Err(ChunkerError::Cancelled)),
        "expected Cancelled on pre-cancelled zero-byte input, got {res:?}"
    );

    let bundle_dir = temp.path().join("precancelled_empty.txt.chunks");
    assert!(!bundle_dir.join("manifest.json").exists());
}

struct ProbeCancellingReader {
    token: Arc<AtomicBool>,
    calls: usize,
}

impl Read for ProbeCancellingReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.calls += 1;
        assert_eq!(self.calls, 1, "unexpected second probe");
        assert_eq!(buf.len(), 1);
        self.token.store(true, Ordering::Relaxed);
        Ok(0)
    }
}

impl Seek for ProbeCancellingReader {
    fn seek(&mut self, _pos: std::io::SeekFrom) -> std::io::Result<u64> {
        Ok(0)
    }
}

#[test]
fn test_zero_byte_cancellation_during_growth_probe_preserves_surplus_chunk() {
    let temp = common::make_temp_dir();
    let bundle_dir = temp.path().join("zero_probe_cancel.bin.chunks");
    std::fs::create_dir_all(&bundle_dir).unwrap();

    // Pre-create a surplus chunk that would be deleted if clean_orphan_chunks ran
    let surplus = bundle_dir.join("part-0099.chk");
    std::fs::write(&surplus, b"surplus orphan").unwrap();

    let token = Arc::new(AtomicBool::new(false));
    let mut reader = ProbeCancellingReader {
        token: token.clone(),
        calls: 0,
    };
    let before = snapshot_bundle_dir(&bundle_dir);

    let res = split_with_reader_unstable(
        &mut reader,
        "zero_probe_cancel.bin",
        0,
        1024,
        1024,
        temp.path(),
        Some(&token),
        |_| panic!("unexpected empty progress"),
    );

    assert_cancelled(res.unwrap_err());
    assert_eq!(reader.calls, 1);
    assert_eq!(snapshot_bundle_dir(&bundle_dir), before);

    // Surplus chunk must survive: cancellation happened before clean_orphan_chunks
    assert!(
        surplus.is_file(),
        "surplus part-0099.chk must survive when cancelled during zero-byte growth probe"
    );

    // No manifest was written
    assert!(!bundle_dir.join("manifest.json").exists());
}

// ── Fix 1: Growth detection ───────────────────────────────────────────────────

/// (a) Growth aligned to the buffer boundary: expected 16, buffer 8, source 24.
/// The read loop exits cleanly after reading 16 bytes (2 buffer-fills); the
/// probe must detect the remaining 8 bytes and return InvalidData.
#[test]
fn test_growth_aligned_to_buffer_boundary() {
    let temp = common::make_temp_dir();
    let expected_size: u64 = 16;
    let buffer_size: usize = 8;
    let chunk_size: u64 = 16; // one chunk covering all expected bytes

    // Source is 24 bytes: 8 bytes beyond expected_size, aligned to buffer_size
    let data = common::seeded_bytes(901, 24);
    let mut reader = common::GrowingReader::new(data);

    let res = split_with_reader_unstable(
        &mut reader,
        "aligned_growth.bin",
        expected_size,
        chunk_size,
        buffer_size,
        temp.path(),
        None,
        |_| {},
    );

    match res {
        Err(ChunkerError::Io(err)) => {
            assert_eq!(err.kind(), ErrorKind::InvalidData, "must be InvalidData");
            assert!(
                err.to_string().contains("grew"),
                "error message must mention growth: {err}"
            );
        }
        other => panic!("expected InvalidData growth error, got {other:?}"),
    }

    // No manifest must exist
    let bundle_dir = temp.path().join("aligned_growth.bin.chunks");
    assert!(!bundle_dir.join("manifest.json").exists());
}

/// (b) Expected 0 but source has bytes: the zero-byte path must probe and
/// detect growth.
#[test]
fn test_growth_zero_expected_non_empty_source() {
    let temp = common::make_temp_dir();
    // Source has 5 bytes but we claim expected_size=0
    let data = common::seeded_bytes(902, 5);
    let mut reader = common::GrowingReader::new(data);

    let res = split_with_reader_unstable(
        &mut reader,
        "zero_growth.bin",
        0,
        1024,
        1024,
        temp.path(),
        None,
        |_| {},
    );

    match res {
        Err(ChunkerError::Io(err)) => {
            assert_eq!(err.kind(), ErrorKind::InvalidData, "must be InvalidData");
            assert!(
                err.to_string().contains("grew"),
                "error message must mention growth: {err}"
            );
        }
        other => panic!("expected InvalidData for zero-expected non-empty source, got {other:?}"),
    }

    let bundle_dir = temp.path().join("zero_growth.bin.chunks");
    assert!(!bundle_dir.join("manifest.json").exists());
}

/// (c) Source is exactly expected_size: probe returns 0, split succeeds.
#[test]
fn test_no_false_growth_when_source_is_exact_size() {
    let temp = common::make_temp_dir();
    let expected_size: u64 = 16;
    let buffer_size: usize = 8;
    let chunk_size: u64 = 16;

    let data = common::seeded_bytes(903, expected_size as usize);
    let mut reader = Cursor::new(data);

    let summary = split_with_reader_unstable(
        &mut reader,
        "exact_size.bin",
        expected_size,
        chunk_size,
        buffer_size,
        temp.path(),
        None,
        |_| {},
    )
    .expect("exact-size source must succeed; probe must return 0");

    let bundle_dir = summary.bundle_path;
    assert!(bundle_dir.join("manifest.json").exists());
    let manifest = load_manifest(&bundle_dir).unwrap();
    assert_eq!(manifest.total_chunks, 1);
    assert_eq!(manifest.original_file.size_bytes, expected_size);
    validate_manifest(&manifest).unwrap();
}

// ── Fix 2: Cancellation before orphan cleanup ─────────────────────────────────

/// Cancel from the FINAL progress callback (all chunks written, no manifest yet).
/// A surplus `part-0099.chk` must survive (orphan cleanup was not reached).
/// All written chunks must exist. No manifest. No .tmp files.
#[test]
fn test_cancellation_before_orphan_cleanup_preserves_surplus_chunk() {
    let temp = common::make_temp_dir();
    let chunk_size = 50u64;
    let buffer_size = 50usize;
    let total_bytes = 100u64; // 2 chunks

    let data = common::seeded_bytes(1001, total_bytes as usize);
    let bundle_dir = temp.path().join("cancel_preorphan.bin.chunks");
    std::fs::create_dir_all(&bundle_dir).unwrap();

    let surplus = bundle_dir.join("part-0099.chk");

    let mut reader = Cursor::new(data);
    let token = Arc::new(AtomicBool::new(false));
    let token_clone = token.clone();
    let bundle_dir_clone = bundle_dir.clone();

    let res = split_with_reader_unstable(
        &mut reader,
        "cancel_preorphan.bin",
        total_bytes,
        chunk_size,
        buffer_size,
        temp.path(),
        Some(&token),
        move |ev| {
            if ev.bytes_processed == total_bytes {
                // Create surplus orphan chunk from inside final progress callback (after early cleanup)
                let surplus = bundle_dir_clone.join("part-0099.chk");
                std::fs::write(&surplus, b"surplus data").unwrap();
                // Final callback — set after all chunks written, before end-of-split orphan cleanup
                token_clone.store(true, Ordering::Relaxed);
            }
        },
    );

    assert!(
        matches!(res, Err(ChunkerError::Cancelled)),
        "expected Cancelled, got {res:?}"
    );

    // Both written chunks retained
    assert!(
        bundle_dir.join("part-0000.chk").is_file(),
        "part-0000 must exist"
    );
    assert!(
        bundle_dir.join("part-0001.chk").is_file(),
        "part-0001 must exist"
    );

    // Surplus chunk must NOT have been cleaned (orphan cleanup not reached)
    assert!(
        surplus.exists(),
        "surplus part-0099.chk must survive when cancelled before orphan cleanup"
    );

    // No manifest, no .tmp files
    assert!(
        !bundle_dir.join("manifest.json").exists(),
        "must have no manifest"
    );
    for entry in std::fs::read_dir(&bundle_dir).unwrap().flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        assert!(!name.ends_with(".tmp"), "found .tmp file: {name}");
    }
}

// ── Entry cancellation check coverage ────────────────────────────────────────

/// Token is set before calling split on a non-empty source; must return
/// Cancelled immediately at entry without reading or writing anything.
#[test]
fn test_precancelled_non_empty_input_at_entry() {
    // The entry check fires BEFORE any side effects (create_dir_all, remove_file).
    // We prove this by pre-creating the bundle dir with a stale manifest.json and
    // asserting the stale manifest is still there after the call — which can only
    // be true if the entry check ran before the remove_file side-effect.
    let temp = common::make_temp_dir();

    // Pre-create the bundle directory and place a stale manifest inside it.
    let bundle_dir = temp.path().join("pre_cancel_entry.bin.chunks");
    std::fs::create_dir_all(&bundle_dir).unwrap();
    let stale_manifest = bundle_dir.join("manifest.json");
    std::fs::write(&stale_manifest, b"stale").unwrap();

    let data = common::seeded_bytes(5555, 100);
    let mut reader = Cursor::new(data);
    let token = Arc::new(AtomicBool::new(true)); // already set at entry

    let res = split_with_reader_unstable(
        &mut reader,
        "pre_cancel_entry.bin",
        100,
        50,
        50,
        temp.path(),
        Some(&token),
        |_| {},
    );

    assert!(
        matches!(res, Err(ChunkerError::Cancelled)),
        "expected Cancelled at entry, got {res:?}"
    );

    // The stale manifest must still exist: the entry check must have returned
    // Cancelled before the remove_file(old_manifest) side-effect ran.
    assert!(
        stale_manifest.exists(),
        "stale manifest was removed — entry check did not fire before remove_file"
    );
}

#[test]
fn test_cancellation_pre_save_check_after_orphan_cleanup() {
    let temp = common::make_temp_dir();
    let chunk_size = 50u64;
    let buffer_size = 50usize;
    let total_bytes = 100u64; // 2 chunks: part-0000.chk, part-0001.chk

    let data = common::seeded_bytes(777, total_bytes as usize);
    let mut reader = Cursor::new(data);
    let token = Arc::new(AtomicBool::new(false));
    let token_clone = token.clone();
    let created_flag = Arc::new(AtomicBool::new(false));
    let created_flag_clone = created_flag.clone();

    let bundle_dir = temp.path().join("cancel_pre_save.bin.chunks");
    std::fs::create_dir_all(&bundle_dir).unwrap();

    // Watcher thread: wait until surplus chunks are created by final progress callback,
    // then wait until clean_orphan_chunks starts deleting them (count < 100),
    // then set the cancellation token before manifest save.
    let bundle_dir_clone = bundle_dir.clone();
    let watcher = std::thread::spawn(move || {
        let start = std::time::Instant::now();
        loop {
            if start.elapsed() > std::time::Duration::from_secs(5) {
                return;
            }
            if !created_flag_clone.load(Ordering::SeqCst) {
                std::thread::yield_now();
                continue;
            }
            let count = std::fs::read_dir(&bundle_dir_clone)
                .map(|entries| {
                    entries
                        .flatten()
                        .filter(|e| {
                            e.file_name()
                                .to_str()
                                .is_some_and(|n| n.starts_with("part-01"))
                        })
                        .count()
                })
                .unwrap_or(100);

            if count < 100 {
                // clean_orphan_chunks has started removing files!
                // Set cancellation token for the pre-save check.
                token_clone.store(true, Ordering::SeqCst);
                return;
            }
            std::thread::yield_now();
        }
    });

    let bundle_dir_for_progress = bundle_dir.clone();
    let res = split_with_reader_unstable(
        &mut reader,
        "cancel_pre_save.bin",
        total_bytes,
        chunk_size,
        buffer_size,
        temp.path(),
        Some(&token),
        move |ev| {
            if ev.bytes_processed == total_bytes {
                // Create 100 surplus orphan chunks from inside final progress callback
                for i in 100..200 {
                    let p = bundle_dir_for_progress.join(format!("part-{:04}.chk", i));
                    std::fs::write(&p, b"orphan").unwrap();
                }
                created_flag.store(true, Ordering::SeqCst);
            }
        },
    );

    let _ = watcher.join();

    assert!(
        matches!(res, Err(ChunkerError::Cancelled)),
        "expected Cancelled from pre-save check, got {res:?}"
    );

    // Both valid chunks were created
    assert!(bundle_dir.join("part-0000.chk").is_file());
    assert!(bundle_dir.join("part-0001.chk").is_file());

    // No manifest must be written
    assert!(
        !bundle_dir.join("manifest.json").exists(),
        "manifest.json must not exist when cancelled before save"
    );
}

fn read_file_content(path: &std::path::Path) -> Vec<u8> {
    use std::io::Read;
    let mut file = std::fs::File::open(path).unwrap();
    let mut buf = Vec::new();
    file.read_to_end(&mut buf).unwrap();
    buf
}

#[test]
fn test_split_chunk_temp_is_directory() {
    let temp = common::make_temp_dir();

    // Scratch layout probe to determine platform error kind for create_new on directory
    let scratch_dir = temp.path().join("scratch_dir");
    std::fs::create_dir_all(&scratch_dir).unwrap();
    let scratch_res = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&scratch_dir);
    let scratch_err = scratch_res.expect_err("create_new on directory must fail");
    let scratch_kind = scratch_err.kind();
    let scratch_raw = scratch_err.raw_os_error();

    let bundle_dir = temp.path().join("dir_tmp.bin.chunks");
    std::fs::create_dir_all(&bundle_dir).unwrap();
    let tmp_path = bundle_dir.join("part-0000.chk.tmp");
    std::fs::create_dir_all(&tmp_path).unwrap();
    let marker_file = tmp_path.join("marker.txt");
    let marker_bytes = b"marker content inside chunk temp directory".to_vec();
    std::fs::write(&marker_file, &marker_bytes).unwrap();

    let data = vec![0x42u8; 100];
    let mut reader = Cursor::new(data);
    let mut progress_count = 0;
    let res = split_with_reader_unstable(
        &mut reader,
        "dir_tmp.bin",
        100,
        100,
        100,
        temp.path(),
        None,
        |_| progress_count += 1,
    );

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
    assert_eq!(read_file_content(&marker_file), marker_bytes);
    assert!(!bundle_dir.join("part-0000.chk").exists());
    assert_eq!(progress_count, 0);
}

#[test]
fn test_split_errors_when_regular_file_at_bundle_path() {
    let temp = common::make_temp_dir();

    // Scratch probe: on Windows, std::fs::create_dir_all on an existing regular file
    // fails with AlreadyExists (OS error 183) before split reaches startup cleanup.
    let scratch_file = temp.path().join("scratch_blocker.bin");
    std::fs::write(&scratch_file, b"scratch").unwrap();
    let scratch_err = std::fs::create_dir_all(&scratch_file)
        .expect_err("create_dir_all over regular file must fail");

    let bundle_path = temp.path().join("blocked.bin.chunks");
    let blocker_bytes = b"existing regular file blocking bundle path".to_vec();
    std::fs::write(&bundle_path, &blocker_bytes).unwrap();

    let mut reader = Cursor::new(b"payload123".to_vec());
    let mut progress_count = 0;
    let res = split_with_reader_unstable(
        &mut reader,
        "blocked.bin",
        10,
        1024,
        1024,
        temp.path(),
        None,
        |_| progress_count += 1,
    );

    match res {
        Err(ref err @ ChunkerError::Io(ref io_err)) => {
            assert_eq!(io_err.kind(), scratch_err.kind());
            assert_eq!(io_err.raw_os_error(), scratch_err.raw_os_error());
            assert_eq!(err.to_string(), format!("I/O error: {scratch_err}"));
        }
        other => panic!(
            "expected ChunkerError::Io({:?}), got {other:?}",
            scratch_err.kind()
        ),
    }

    assert!(bundle_path.is_file());
    assert_eq!(read_file_content(&bundle_path), blocker_bytes);
    assert_eq!(progress_count, 0);
}

struct StrictZeroIoReader;

impl Read for StrictZeroIoReader {
    fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
        panic!("source reader must not be read when manifest preflight exceeds limit");
    }
}

impl Seek for StrictZeroIoReader {
    fn seek(&mut self, _pos: std::io::SeekFrom) -> std::io::Result<u64> {
        panic!("source reader must not be seeked when manifest preflight exceeds limit");
    }
}

#[test]
fn test_split_preflight_refuses_oversize_manifest_on_fresh_dir() {
    const CAP: u64 = 32 * 1024 * 1024;
    let temp = common::make_temp_dir();
    let expected_msg = format!("Invalid manifest: Manifest exceeds the {CAP}-byte size limit");

    let mut reader = StrictZeroIoReader;
    let mut progress_count = 0usize;
    let res = split_with_reader_unstable(
        &mut reader,
        "oversize.bin",
        250_000,
        1,
        1024,
        temp.path(),
        None,
        |_| progress_count += 1,
    );

    match res {
        Err(ref err @ ChunkerError::InvalidManifest(_)) => {
            assert_eq!(err.to_string(), expected_msg);
        }
        other => panic!("expected InvalidManifest on oversize manifest preflight, got {other:?}"),
    }

    assert!(!temp.path().join("oversize.bin.chunks").exists());
    assert_eq!(progress_count, 0);
}

#[derive(Debug, PartialEq, Eq)]
enum BundleEntrySnapshot {
    File(Vec<u8>),
    Dir,
    Other,
}

fn snapshot_bundle_dir(
    bundle_dir: &std::path::Path,
) -> std::collections::BTreeMap<String, BundleEntrySnapshot> {
    let mut map = std::collections::BTreeMap::new();
    for entry in std::fs::read_dir(bundle_dir).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().to_string_lossy().into_owned();
        let ft = entry.file_type().unwrap();
        let value = if ft.is_file() {
            BundleEntrySnapshot::File(read_file_content(&entry.path()))
        } else if ft.is_dir() {
            BundleEntrySnapshot::Dir
        } else {
            BundleEntrySnapshot::Other
        };
        map.insert(name, value);
    }
    map
}

#[test]
fn test_split_preflight_refuses_oversize_manifest_preserves_existing_bundle() {
    const CAP: u64 = 32 * 1024 * 1024;
    let temp = common::make_temp_dir();
    let expected_msg = format!("Invalid manifest: Manifest exceeds the {CAP}-byte size limit");

    // 1. Create a real, valid existing bundle through the split path and verify it.
    let initial_payload = common::seeded_bytes(0xE115_716E, 250);
    let mut initial_reader = Cursor::new(initial_payload.clone());
    let summary = split_with_reader_unstable(
        &mut initial_reader,
        "existing.bin",
        initial_payload.len() as u64,
        100,
        1024,
        temp.path(),
        None,
        |_| {},
    )
    .expect("initial split must succeed");
    let bundle_dir = summary.bundle_path;
    assert_eq!(bundle_dir, temp.path().join("existing.bin.chunks"));
    chunker_core::verify_bundle(&bundle_dir, None, |_| {})
        .expect("initial bundle must pass verify_bundle");

    // 2. Add stale manifest temp, stale chunk temp, and orphan chunk fixtures, then snapshot everything.
    std::fs::write(bundle_dir.join("part-9999.chk"), b"preserved orphan chunk").unwrap();
    std::fs::write(
        bundle_dir.join("part-0000.chk.tmp"),
        b"preserved stale chunk tmp",
    )
    .unwrap();
    std::fs::write(
        bundle_dir.join("manifest.json.tmp"),
        b"preserved stale manifest tmp",
    )
    .unwrap();

    let snapshot_before = snapshot_bundle_dir(&bundle_dir);

    // 3. Oversized split attempt targeting the exact same bundle directory must fail cleanly before any I/O.
    let mut reader = StrictZeroIoReader;
    let mut progress_count = 0usize;
    let res = split_with_reader_unstable(
        &mut reader,
        "existing.bin",
        250_000,
        1,
        1024,
        temp.path(),
        None,
        |_| progress_count += 1,
    );

    match res {
        Err(ref err @ ChunkerError::InvalidManifest(_)) => {
            assert_eq!(err.to_string(), expected_msg);
        }
        other => panic!("expected InvalidManifest on oversize manifest preflight, got {other:?}"),
    }

    assert_eq!(progress_count, 0);

    // 4. Directory contents must be completely unchanged and the preserved bundle must still verify.
    let snapshot_after = snapshot_bundle_dir(&bundle_dir);
    assert_eq!(snapshot_after, snapshot_before);
    chunker_core::verify_bundle(&bundle_dir, None, |_| {})
        .expect("preserved bundle must still pass verify_bundle");
}

#[test]
fn test_split_verify_merge_round_trip_through_manifest_cap() {
    let temp = common::make_temp_dir();
    let payload = common::seeded_bytes(0x5A17_C4A9, 12_345);
    let mut reader = Cursor::new(payload.clone());

    let summary = split_with_reader_unstable(
        &mut reader,
        "roundtrip.bin",
        payload.len() as u64,
        1000,
        1024,
        temp.path(),
        None,
        |_| {},
    )
    .expect("normal multi-chunk split should pass manifest cap");

    let manifest = load_manifest(&summary.bundle_path).expect("load_manifest should succeed");
    assert!(validate_manifest(&manifest).is_ok());
    assert_eq!(manifest.total_chunks, 13);

    chunker_core::verify_bundle(&summary.bundle_path, None, |_| {})
        .expect("verify_bundle should succeed");

    let merged_out = temp.path().join("merged.bin");
    chunker_core::merge_bundle(&summary.bundle_path, Some(&merged_out), false, None, |_| {})
        .expect("merge_bundle should succeed");
    assert_eq!(read_file_content(&merged_out), payload);
}
