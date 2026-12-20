use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::process::Command;

fn chunker_bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_chunker"))
}

fn assert_version(flag: &str) {
    let result = chunker_bin().arg(flag).output().unwrap();
    assert_eq!(result.status.code(), Some(0), "{result:?}");
    assert!(result.stderr.is_empty(), "{result:?}");
    let expected = format!("chunker {}\n", env!("CARGO_PKG_VERSION"));
    assert_eq!(result.stdout, expected.as_bytes());
}

#[test]
fn root_long_version() {
    assert_version("--version");
}

#[test]
fn root_short_version() {
    assert_version("-V");
}

#[test]
fn root_help_lists_version_and_commands() {
    let result = chunker_bin().arg("--help").output().unwrap();
    assert_eq!(result.status.code(), Some(0), "{result:?}");
    assert!(result.stderr.is_empty(), "{result:?}");
    let help = String::from_utf8(result.stdout).unwrap();
    assert!(help.contains("-V, --version"), "{help}");
    for command in ["split", "merge", "verify"] {
        assert!(
            help.lines()
                .any(|line| line.split_whitespace().next() == Some(command)),
            "{help}"
        );
    }
}

#[test]
fn root_missing_command_is_usage_error() {
    let result = chunker_bin().output().unwrap();
    assert_eq!(result.status.code(), Some(2), "{result:?}");
    assert!(result.stdout.is_empty());
    assert!(String::from_utf8_lossy(&result.stderr).contains("Usage:"));
}

#[test]
fn root_unknown_option_is_usage_error() {
    let result = chunker_bin().arg("--unrelated-option").output().unwrap();
    assert_eq!(result.status.code(), Some(2), "{result:?}");
    assert!(result.stdout.is_empty());
    assert!(String::from_utf8_lossy(&result.stderr).contains("--unrelated-option"));
}

fn read_file_bytes(path: &Path) -> Vec<u8> {
    let mut file = File::open(path).expect("failed to open file");
    let mut data = Vec::new();
    file.read_to_end(&mut data).expect("failed to read file");
    data
}

fn folder_spelling_case(cwd: &Path, output: Option<&Path>) {
    let a = Path::new("a").join("Trip.bin");
    let b = Path::new("trip.bin");
    std::fs::create_dir(cwd.join("a")).unwrap();
    std::fs::write(cwd.join(&a), b"OLD").unwrap();
    std::fs::write(cwd.join(b), b"NEW").unwrap();
    let parent = output.unwrap_or(Path::new("."));
    let run = |input: &Path, out: Option<&Path>| {
        let mut cmd = chunker_bin();
        cmd.current_dir(cwd)
            .arg("split")
            .arg(input)
            .args(["--chunk-size", "1"]);
        if let Some(path) = out {
            cmd.arg("--output").arg(path);
        }
        cmd.output().unwrap()
    };
    let success = |result: std::process::Output, dir: &Path, reused: bool| {
        let suffix = if reused { "Reused chunks: 1\n" } else { "" };
        assert_eq!(result.status.code(), Some(0), "{result:?}");
        assert!(result.stderr.is_empty(), "{result:?}");
        assert_eq!(
            result.stdout,
            format!("Created bundle: {}\n{suffix}", dir.display()).as_bytes()
        );
    };
    let stored = parent.join("Trip.bin.chunks");
    let requested = parent.join("trip.bin.chunks");
    success(run(&a, Some(parent)), &stored, false);
    success(run(&a, Some(parent)), &stored, true);

    // Resolve drive-relative paths only in the child. The fixture is on its
    // current drive and both bare drive forms select that child's cwd.
    let actual = if parent.has_root()
        || matches!(
            parent.components().next(),
            Some(std::path::Component::Prefix(_))
        ) {
        cwd.to_owned()
    } else {
        cwd.join(parent)
    };
    let old = actual.join("Trip.bin.chunks");
    let marker = old.join("manifest.json.tmp");
    std::fs::write(&marker, b"keep").unwrap();
    let names: Vec<_> = std::fs::read_dir(&actual)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert!(names.iter().any(|n| n == "Trip.bin.chunks"));
    assert!(!names.iter().any(|n| n == "trip.bin.chunks"));
    let second = actual.join("trip.bin.chunks");
    let shared = match second.symlink_metadata() {
        Ok(meta) => {
            assert!(meta.is_dir());
            true
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => panic!("unexpected lookup error {e}"),
    };
    let result = run(b, output);
    if shared {
        let diagnostic = format!(
            "error: I/O error: A bundle folder already exists with a different spelling: {}. Choose another output folder to keep both backups, or match the existing spelling to resume or replace it.\n",
            requested.display()
        );
        assert_eq!(result.status.code(), Some(1), "{result:?}");
        assert!(result.stdout.is_empty());
        assert_eq!(result.stderr, diagnostic.as_bytes());
    } else {
        success(result, &requested, false);
        success(run(b, output), &requested, true);
        chunker_core::verify_bundle(&second, None, |_| {}).unwrap();
        assert_eq!(read_file_bytes(&second.join("part-0000.chk")), b"NEW");
    }
    chunker_core::verify_bundle(&old, None, |_| {}).unwrap();
    assert_eq!(read_file_bytes(&old.join("part-0000.chk")), b"OLD");
    assert_eq!(read_file_bytes(&marker), b"keep");
}

#[test]
fn split_source_protection_before_blocked_write() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let bundle = root.join("part-0009.chk.tmp.chunks");
    let input = bundle.join("part-0009.chk.tmp");
    let blocker = bundle.join("part-0000.chk.tmp");
    std::fs::create_dir_all(&blocker).unwrap();
    std::fs::write(&input, b"only copy").unwrap();
    let result = chunker_bin()
        .arg("split")
        .arg(&input)
        .args(["--chunk-size", "1", "--output"])
        .arg(root)
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(2), "{result:?}");
    assert!(result.stdout.is_empty());
    assert_eq!(
        result.stderr,
        b"error: Invalid argument: Split input is also a file managed by the output bundle. Choose a different output folder.\n"
    );
    assert!(blocker.is_dir());
    assert_eq!(std::fs::read_dir(&bundle).unwrap().count(), 2);
    assert_eq!(read_file_bytes(&input), b"only copy");

    let result = chunker_bin()
        .arg("split")
        .arg(&input)
        .args(["--chunk-size", "1"])
        .output()
        .unwrap();
    let safe = bundle.join("part-0009.chk.tmp.chunks");
    assert_eq!(result.status.code(), Some(0), "{result:?}");
    assert!(result.stderr.is_empty());
    assert_eq!(
        result.stdout,
        format!("Created bundle: {}\n", safe.display()).as_bytes()
    );
    chunker_core::verify_bundle(&safe, None, |_| {}).unwrap();
    let restored = root.join("restored.bin");
    chunker_core::merge_bundle(&safe, Some(&restored), false, None, |_| {}).unwrap();
    assert_eq!(read_file_bytes(&restored), b"only copy");
    assert_eq!(read_file_bytes(&input), b"only copy");
}

#[test]
fn split_spelling_omitted_output() {
    let temp = tempfile::tempdir().unwrap();
    folder_spelling_case(temp.path(), None);
}

#[test]
fn split_spelling_relative_output() {
    let temp = tempfile::tempdir().unwrap();
    folder_spelling_case(temp.path(), Some(&Path::new(".").join("backups")));
}

#[cfg(windows)]
#[test]
fn split_spelling_drive_relative_output() {
    for suffix in ["", "."] {
        let temp = tempfile::tempdir().unwrap();
        let drive = windows_drive_letter_for_fixture(temp.path());
        folder_spelling_case(temp.path(), Some(Path::new(&format!("{drive}:{suffix}"))));
    }
}

#[test]
fn test_cli_split_omitted_and_explicit_output() {
    let temp = tempfile::tempdir().unwrap();
    let input_path = temp.path().join("input.bin");
    std::fs::write(&input_path, b"test split data for omitted output").unwrap();

    // Case 1: omitted output (bundle beside input)
    let output1 = chunker_bin()
        .args(["split", input_path.to_str().unwrap(), "--chunk-size", "1"])
        .output()
        .unwrap();

    let bundle1 = temp.path().join("input.bin.chunks");
    assert_eq!(output1.status.code(), Some(0));
    assert!(output1.stderr.is_empty());
    let expected_stdout1 = format!("Created bundle: {}\n", bundle1.display());
    assert_eq!(String::from_utf8_lossy(&output1.stdout), expected_stdout1);
    assert!(bundle1.is_dir());

    // Case 2: explicit output directory
    let out_dir = temp.path().join("explicit_out");
    std::fs::create_dir_all(&out_dir).unwrap();

    let output2 = chunker_bin()
        .args([
            "split",
            input_path.to_str().unwrap(),
            "--output",
            out_dir.to_str().unwrap(),
            "--chunk-size",
            "1",
        ])
        .output()
        .unwrap();

    let bundle2 = out_dir.join("input.bin.chunks");
    assert_eq!(output2.status.code(), Some(0));
    assert!(output2.stderr.is_empty());
    let expected_stdout2 = format!("Created bundle: {}\n", bundle2.display());
    assert_eq!(String::from_utf8_lossy(&output2.stdout), expected_stdout2);
    assert!(bundle2.is_dir());
}

#[test]
fn test_cli_split_default_folder_and_size() {
    let temp = tempfile::tempdir().unwrap();
    let input_dir = temp.path().join("input_dir");
    let work_dir = temp.path().join("work_dir");
    std::fs::create_dir_all(&input_dir).unwrap();
    std::fs::create_dir_all(&work_dir).unwrap();

    let input_path = input_dir.join("sample.bin");
    std::fs::write(&input_path, b"sample content").unwrap();

    // Run chunker from a different directory than the input
    let output = chunker_bin()
        .current_dir(&work_dir)
        .args(["split", input_path.to_str().unwrap()])
        .output()
        .unwrap();

    let bundle_path = input_dir.join("sample.bin.chunks");
    assert_eq!(output.status.code(), Some(0));
    assert!(output.stderr.is_empty());
    let expected_stdout = format!("Created bundle: {}\n", bundle_path.display());
    assert_eq!(String::from_utf8_lossy(&output.stdout), expected_stdout);
    assert!(bundle_path.is_dir());

    // Check that omitting --chunk-size produces exactly 500 * 1_048_576 bytes
    let manifest = chunker_core::load_manifest(&bundle_path).unwrap();
    assert_eq!(manifest.chunk_size_bytes, 500 * 1024 * 1024);
}

#[test]
fn test_cli_split_rejects_directory() {
    let temp = tempfile::tempdir().unwrap();
    let input = Path::new(".").join("folder.bin");
    std::fs::create_dir(temp.path().join(&input)).unwrap();
    let output = chunker_bin()
        .current_dir(temp.path())
        .arg("split")
        .arg(&input)
        .args(["--output", "out"])
        .output()
        .unwrap();

    let expected = format!(
        "error: Invalid argument: Split input must be a regular file: {}\n",
        input.display()
    );
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(output.stdout.is_empty());
    assert_eq!(output.stderr, expected.as_bytes());
    assert!(!temp.path().join("out").try_exists().unwrap());
}

#[test]
fn test_cli_missing_input_split() {
    let temp = tempfile::tempdir().unwrap();
    let missing_path = temp.path().join("non_existent_file.bin");

    let output = chunker_bin()
        .args(["split", missing_path.to_str().unwrap()])
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let os_error = File::open(&missing_path).unwrap_err();
    let expected_err = format!("error: I/O error: {os_error}\n");
    assert_eq!(String::from_utf8_lossy(&output.stderr), expected_err);
}

mod merge_output {
    use super::*;
    use std::fs;

    fn fixture() -> tempfile::TempDir {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::write(root.join("data.bin"), b"NEW").unwrap();
        let split = chunker_bin()
            .current_dir(root)
            .args(["split", "data.bin", "--output", "bundles"])
            .output()
            .unwrap();
        assert_eq!(split.status.code(), Some(0), "{split:?}");
        assert!(split.stderr.is_empty());
        assert_eq!(
            split.stdout,
            format!(
                "Created bundle: {}\n",
                Path::new("bundles").join("data.bin.chunks").display()
            )
            .as_bytes()
        );
        fs::write(root.join("data.bin"), b"KEEP").unwrap();
        fs::write(root.join("neighbor"), b"SAFE").unwrap();
        temp
    }

    fn check(root: &Path, args: &[&str], force: bool, exit: i32, stdout: &str, stderr: &str) {
        let mut cmd = chunker_bin();
        cmd.current_dir(root)
            .args(["merge", "bundles/data.bin.chunks"])
            .args(args);
        if force {
            cmd.arg("--force");
        }
        let res = cmd.output().unwrap();
        assert_eq!(res.status.code(), Some(exit), "{res:?}");
        assert_eq!(res.stdout, stdout.as_bytes());
        assert_eq!(res.stderr, stderr.as_bytes());
        assert_eq!(read_file_bytes(&root.join("neighbor")), b"SAFE");
        assert_eq!(
            read_file_bytes(&root.join("bundles/data.bin.chunks/part-0000.chk")),
            b"NEW"
        );
        assert!(!root.join("data.bin.tmp").try_exists().unwrap());
        assert!(!root.join("missing").try_exists().unwrap());
        assert_eq!(fs::read_dir(root).unwrap().count(), 3);
    }

    #[test]
    fn empty_parser_error() {
        let temp = fixture();
        for args in [&["--output", ""][..], &["--output="]] {
            for force in [false, true] {
                check(
                    temp.path(),
                    args,
                    force,
                    2,
                    "",
                    "error: a value is required for '--output <OUTPUT>' but none was supplied\n\nFor more information, try '--help'.\n",
                );
                assert_eq!(read_file_bytes(&temp.path().join("data.bin")), b"KEEP");
            }
        }
    }

    #[test]
    fn folder_and_parent_errors() {
        let temp = fixture();
        for force in [false, true] {
            for (raw, text) in [
                ("missing/", "Output directory does not exist: missing/"),
                (
                    "missing/new",
                    "Output parent directory does not exist: missing",
                ),
                ("data.bin/.", "Output path is not a directory: data.bin/."),
            ] {
                check(
                    temp.path(),
                    &["--output", raw],
                    force,
                    1,
                    "",
                    &format!("error: I/O error: {text}\n"),
                );
                assert_eq!(read_file_bytes(&temp.path().join("data.bin")), b"KEEP");
            }
        }
    }

    #[test]
    fn missing_dotdot_native_selection() {
        for force in [false, true] {
            let temp = fixture();
            let root = temp.path();
            let raw = "missing/..";
            assert!(!root.join("missing").try_exists().unwrap());
            let args = ["--output", raw];
            #[cfg(windows)]
            {
                assert!(fs::metadata(root.join(raw)).unwrap().is_dir());
                if force {
                    check(
                        root,
                        &args,
                        true,
                        0,
                        "Merged file: missing/..\\data.bin\n",
                        "",
                    );
                } else {
                    check(
                        root,
                        &args,
                        false,
                        1,
                        "",
                        "error: Destination already exists: missing/..\\data.bin. Use --force to overwrite.\n",
                    );
                }
            }
            #[cfg(unix)]
            {
                assert_eq!(
                    fs::metadata(root.join(raw)).unwrap_err().kind(),
                    std::io::ErrorKind::NotFound
                );
                check(
                    root,
                    &args,
                    force,
                    1,
                    "",
                    "error: I/O error: Output directory does not exist: missing/..\n",
                );
            }
            if cfg!(windows) && force {
                assert_eq!(read_file_bytes(&root.join("data.bin")), b"NEW");
            } else {
                assert_eq!(read_file_bytes(&root.join("data.bin")), b"KEEP");
            }
        }
    }
}

#[test]
fn merge_final_folder_is_not_overwrite_consent() {
    use std::fs;

    for payload in [vec![], vec![42; (1 << 20) + 5]] {
        let temp = tempfile::tempdir().unwrap();
        let input = temp.path().join("data.bin");
        let out = temp.path().join("out");
        fs::write(&input, &payload).unwrap();
        fs::create_dir(&out).unwrap();
        let split = chunker_bin()
            .arg("split")
            .arg(&input)
            .arg("--output")
            .arg(&out)
            .args(["--chunk-size", "1"])
            .output()
            .unwrap();
        let bundle = out.join("data.bin.chunks");
        assert_eq!(split.status.code(), Some(0));
        assert_eq!(
            split.stdout,
            format!("Created bundle: {}\n", bundle.display()).as_bytes()
        );
        assert!(split.stderr.is_empty());
        let dest = out.join("data.bin");
        fs::create_dir(&dest).unwrap();
        let child = dest.join("data.bin");
        fs::write(out.join("neighbor"), b"SAFE").unwrap();
        let expected = format!(
            "error: I/O error: Merge destination is a directory: {}. Choose another output file or folder.\n",
            dest.display()
        );
        for occupied in [false, true] {
            if occupied {
                fs::write(&child, b"KEEP").unwrap();
            }
            for explicit in [false, true] {
                for force in [false, true] {
                    let mut cmd = chunker_bin();
                    cmd.arg("merge").arg(&bundle);
                    if explicit {
                        cmd.arg("--output").arg(&out);
                    }
                    if force {
                        cmd.arg("--force");
                    }
                    let res = cmd.output().unwrap();
                    assert_eq!(res.status.code(), Some(1));
                    assert!(res.stdout.is_empty());
                    assert_eq!(res.stderr, expected.as_bytes());
                    assert_eq!(fs::read_dir(&out).unwrap().count(), 3);
                    assert_eq!(fs::read_dir(&dest).unwrap().count(), usize::from(occupied));
                    if occupied {
                        assert_eq!(read_file_bytes(&child), b"KEEP");
                    }
                    assert_eq!(read_file_bytes(&out.join("neighbor")), b"SAFE");
                    assert_eq!(read_file_bytes(&input), payload);
                }
            }
        }
    }
}

#[test]
fn forced_merge_still_selects_folder() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let src = root.join("data.bin");
    std::fs::write(&src, b"NEW").unwrap();
    let split = chunker_bin().arg("split").arg(&src).output().unwrap();
    let bundle = root.join("data.bin.chunks");
    assert_eq!(split.status.code(), Some(0));
    assert_eq!(
        split.stdout,
        format!("Created bundle: {}\n", bundle.display()).as_bytes()
    );
    assert!(split.stderr.is_empty());
    std::fs::write(&src, b"OLD").unwrap();
    let res = chunker_bin()
        .arg("merge")
        .arg(bundle)
        .args(["--force", "--output"])
        .arg(root)
        .output()
        .unwrap();
    assert_eq!(res.status.code(), Some(0));
    assert!(res.stderr.is_empty());
    assert_eq!(
        res.stdout,
        format!("Merged file: {}\n", src.display()).as_bytes()
    );
    assert_eq!(read_file_bytes(&src), b"NEW");
    assert_eq!(std::fs::read_dir(root).unwrap().count(), 2);
}

#[test]
fn test_cli_merge_round_trip_and_modes() {
    let temp = tempfile::tempdir().unwrap();
    let orig_data = b"hello world merge test content bytes";
    let input_path = temp.path().join("test_input.bin");
    std::fs::write(&input_path, orig_data).unwrap();

    let split_out_dir = temp.path().join("split_dir");
    std::fs::create_dir_all(&split_out_dir).unwrap();

    let split_res = chunker_bin()
        .args([
            "split",
            input_path.to_str().unwrap(),
            "--output",
            split_out_dir.to_str().unwrap(),
            "--chunk-size",
            "1",
        ])
        .output()
        .unwrap();
    assert_eq!(split_res.status.code(), Some(0));
    let bundle_path = split_out_dir.join("test_input.bin.chunks");
    assert_eq!(
        String::from_utf8_lossy(&split_res.stdout),
        format!("Created bundle: {}\n", bundle_path.display())
    );
    assert!(split_res.stderr.is_empty());

    // Case 1: Default merge (no flags), destination is absent before merge
    let default_dest = split_out_dir.join("test_input.bin");
    assert!(!default_dest.exists());

    let merge1 = chunker_bin()
        .args(["merge", bundle_path.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(merge1.status.code(), Some(0));
    assert!(merge1.stderr.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&merge1.stdout),
        format!("Merged file: {}\n", default_dest.display())
    );
    assert_eq!(read_file_bytes(&default_dest), orig_data);

    // Case 2: Overwrite refusal without --force
    let merge2 = chunker_bin()
        .args(["merge", bundle_path.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(merge2.status.code(), Some(1));
    assert!(merge2.stdout.is_empty());
    let expected_err = format!(
        "error: Destination already exists: {}. Use --force to overwrite.\n",
        default_dest.display()
    );
    assert_eq!(String::from_utf8_lossy(&merge2.stderr), expected_err);
    assert_eq!(read_file_bytes(&default_dest), orig_data);

    // Case 3: Forced replacement (--force)
    std::fs::write(&default_dest, b"modified corrupt destination bytes").unwrap();
    let merge3 = chunker_bin()
        .args(["merge", bundle_path.to_str().unwrap(), "--force"])
        .output()
        .unwrap();
    assert_eq!(merge3.status.code(), Some(0));
    assert!(merge3.stderr.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&merge3.stdout),
        format!("Merged file: {}\n", default_dest.display())
    );
    assert_eq!(read_file_bytes(&default_dest), orig_data);

    // Case 4: Existing directory as output
    let out_dir = temp.path().join("merge_target_dir");
    std::fs::create_dir_all(&out_dir).unwrap();
    let merge4 = chunker_bin()
        .args([
            "merge",
            bundle_path.to_str().unwrap(),
            "--output",
            out_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    let target_dest = out_dir.join("test_input.bin");
    assert_eq!(merge4.status.code(), Some(0));
    assert!(merge4.stderr.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&merge4.stdout),
        format!("Merged file: {}\n", target_dest.display())
    );
    assert_eq!(read_file_bytes(&target_dest), orig_data);

    // Case 5: Exact file path as output
    let custom_dest = temp.path().join("custom_merged.bin");
    let merge5 = chunker_bin()
        .args([
            "merge",
            bundle_path.to_str().unwrap(),
            "--output",
            custom_dest.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(merge5.status.code(), Some(0));
    assert!(merge5.stderr.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&merge5.stdout),
        format!("Merged file: {}\n", custom_dest.display())
    );
    assert_eq!(read_file_bytes(&custom_dest), orig_data);
}

#[test]
fn test_cli_verify_success_and_corruption() {
    let temp = tempfile::tempdir().unwrap();
    let input_path = temp.path().join("verify_input.bin");
    std::fs::write(&input_path, b"data to verify in bundle").unwrap();

    let split_res = chunker_bin()
        .args(["split", input_path.to_str().unwrap(), "--chunk-size", "1"])
        .output()
        .unwrap();
    assert_eq!(split_res.status.code(), Some(0));
    let bundle_path = temp.path().join("verify_input.bin.chunks");
    assert_eq!(
        String::from_utf8_lossy(&split_res.stdout),
        format!("Created bundle: {}\n", bundle_path.display())
    );
    assert!(split_res.stderr.is_empty());

    // Verify success
    let verify1 = chunker_bin()
        .args(["verify", bundle_path.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(verify1.status.code(), Some(0));
    assert!(verify1.stderr.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&verify1.stdout),
        format!("Verified bundle: {}\n", bundle_path.display())
    );

    // Corrupt a chunk
    let chunk_path = bundle_path.join("part-0000.chk");
    let mut chunk_bytes = read_file_bytes(&chunk_path);
    chunk_bytes[0] ^= 0xFF;
    std::fs::write(&chunk_path, chunk_bytes).unwrap();

    let verify2 = chunker_bin()
        .args(["verify", bundle_path.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(verify2.status.code(), Some(1));
    assert!(verify2.stdout.is_empty());
    let expected_hash = "80731cc3538e67bd638ae28b057b60b77fa555a09c78ad1b7cbd91de3b4275b8";
    let actual_hash = "78e99a9ad156aa4f33d42f7c782994e3bb4fa849a7d5e1fa7442e94603dff9df";
    let expected_diag = format!(
        "error: Hash mismatch for part-0000.chk: expected {expected_hash}, got {actual_hash}\n"
    );
    assert_eq!(String::from_utf8_lossy(&verify2.stderr), expected_diag);
}

#[test]
fn test_cli_bundle_path_is_regular_file_or_missing() {
    let temp = tempfile::tempdir().unwrap();
    let regular_file = temp.path().join("not_a_dir.bin");
    std::fs::write(&regular_file, b"i am a regular file").unwrap();

    let expected_dir_err = format!(
        "error: Invalid argument: Bundle path must be a directory: {}\n",
        regular_file.display()
    );

    // Merge with regular file
    let merge_reg = chunker_bin()
        .args(["merge", regular_file.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(merge_reg.status.code(), Some(2));
    assert!(merge_reg.stdout.is_empty());
    assert_eq!(String::from_utf8_lossy(&merge_reg.stderr), expected_dir_err);

    // Verify with regular file
    let verify_reg = chunker_bin()
        .args(["verify", regular_file.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(verify_reg.status.code(), Some(2));
    assert!(verify_reg.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&verify_reg.stderr),
        expected_dir_err
    );

    // Missing bundle path
    let missing_bundle = temp.path().join("missing_bundle.chunks");
    let os_error = File::open(missing_bundle.join("manifest.json")).unwrap_err();
    let expected_io_err = format!("error: I/O error: {os_error}\n");

    let merge_miss = chunker_bin()
        .args(["merge", missing_bundle.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(merge_miss.status.code(), Some(1));
    assert!(merge_miss.stdout.is_empty());
    assert_eq!(String::from_utf8_lossy(&merge_miss.stderr), expected_io_err);

    let verify_miss = chunker_bin()
        .args(["verify", missing_bundle.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(verify_miss.status.code(), Some(1));
    assert!(verify_miss.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&verify_miss.stderr),
        expected_io_err
    );
}

#[test]
fn test_cli_clap_failures_and_help() {
    // Bad flag
    let bad_flag = chunker_bin().arg("--bad-flag").output().unwrap();
    assert_eq!(bad_flag.status.code(), Some(2));
    assert!(bad_flag.stdout.is_empty());
    let bad_flag_stderr = String::from_utf8_lossy(&bad_flag.stderr);
    assert!(
        bad_flag_stderr.contains("--bad-flag"),
        "Expected stderr to contain '--bad-flag', got: {bad_flag_stderr}"
    );

    // Non-numeric size
    let non_num = chunker_bin()
        .args(["split", "input.bin", "--chunk-size", "abc"])
        .output()
        .unwrap();
    assert_eq!(non_num.status.code(), Some(2));
    assert!(non_num.stdout.is_empty());
    let non_num_err = "abc".parse::<u64>().unwrap_err().to_string();
    assert!(String::from_utf8_lossy(&non_num.stderr).contains(&non_num_err));

    // Size 0
    let size_zero = chunker_bin()
        .args(["split", "input.bin", "--chunk-size", "0"])
        .output()
        .unwrap();
    assert_eq!(size_zero.status.code(), Some(2));
    assert!(size_zero.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&size_zero.stderr).contains("chunk size must be at least 1 MiB")
    );

    // Size 17592186044416 (checked_mul overflow)
    let size_overflow = chunker_bin()
        .args(["split", "input.bin", "--chunk-size", "17592186044416"])
        .output()
        .unwrap();
    assert_eq!(size_overflow.status.code(), Some(2));
    assert!(size_overflow.stdout.is_empty());
    assert!(String::from_utf8_lossy(&size_overflow.stderr).contains("chunk size is too large"));

    // Size 18446744073709551616 (2^64, u64 parse error)
    let size_2_64 = chunker_bin()
        .args(["split", "input.bin", "--chunk-size", "18446744073709551616"])
        .output()
        .unwrap();
    assert_eq!(size_2_64.status.code(), Some(2));
    assert!(size_2_64.stdout.is_empty());
    let expected_u64_err = "18446744073709551616"
        .parse::<u64>()
        .unwrap_err()
        .to_string();
    let err_str = String::from_utf8_lossy(&size_2_64.stderr);
    assert!(err_str.contains(&expected_u64_err));
    assert!(!err_str.contains("chunk size is too large"));

    // --help succeeds (exit 0)
    let help = chunker_bin().arg("--help").output().unwrap();
    assert_eq!(help.status.code(), Some(0));
    assert!(help.stderr.is_empty());
    assert!(String::from_utf8_lossy(&help.stdout).contains("Usage:"));
}

#[test]
fn test_cli_resume_fixture() {
    let temp = tempfile::tempdir().unwrap();
    let sample_path = temp.path().join("sample.bin");

    // 1 MiB of zeros followed by one 0xA5 byte
    let mut data = vec![0u8; 1024 * 1024];
    data.push(0xA5);
    std::fs::write(&sample_path, &data).unwrap();

    let abs_sample_path = sample_path.canonicalize().unwrap();

    // Run 1: Split at chunk size 1 MiB
    let run1 = chunker_bin()
        .args([
            "split",
            abs_sample_path.to_str().unwrap(),
            "--chunk-size",
            "1",
        ])
        .output()
        .unwrap();

    let bundle_path = abs_sample_path.parent().unwrap().join(format!(
        "{}.chunks",
        abs_sample_path.file_name().unwrap().to_str().unwrap()
    ));

    assert_eq!(run1.status.code(), Some(0));
    assert!(run1.stderr.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&run1.stdout),
        format!("Created bundle: {}\n", bundle_path.display())
    );

    // Delete ONLY part-0001.chk, leaving the manifest
    let chunk1_path = bundle_path.join("part-0001.chk");
    assert!(chunk1_path.exists());
    std::fs::remove_file(&chunk1_path).unwrap();

    // Run 2: Identical command
    let run2 = chunker_bin()
        .args([
            "split",
            abs_sample_path.to_str().unwrap(),
            "--chunk-size",
            "1",
        ])
        .output()
        .unwrap();

    assert_eq!(run2.status.code(), Some(0));
    assert!(run2.stderr.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&run2.stdout),
        format!(
            "Created bundle: {}\nReused chunks: 1\n",
            bundle_path.display()
        )
    );

    // Read the restored chunk and assert it is exactly [0xA5]
    let restored_chunk_bytes = read_file_bytes(&chunk1_path);
    assert_eq!(restored_chunk_bytes, vec![0xA5]);
}

#[test]
fn test_cli_zero_byte_split() {
    let temp = tempfile::tempdir().unwrap();
    let empty_path = temp.path().join("empty.bin");
    std::fs::write(&empty_path, b"").unwrap();

    let output = chunker_bin()
        .args(["split", empty_path.to_str().unwrap(), "--chunk-size", "1"])
        .output()
        .unwrap();

    let bundle_path = temp.path().join("empty.bin.chunks");
    assert_eq!(output.status.code(), Some(0));
    assert!(output.stderr.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!("Created bundle: {}\n", bundle_path.display())
    );
}

fn snapshot_cli_dir_entries(dir: &Path) -> Vec<(String, bool, bool, Option<Vec<u8>>)> {
    let mut out = Vec::new();
    for entry_res in std::fs::read_dir(dir).unwrap() {
        let entry = entry_res.unwrap();
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path).unwrap();
        let ft = meta.file_type();
        let contents = if ft.is_file() {
            Some(read_file_bytes(&path))
        } else {
            None
        };
        out.push((
            entry.file_name().to_string_lossy().into_owned(),
            ft.is_file(),
            ft.is_dir(),
            contents,
        ));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

#[test]
fn test_cli_merge_dot_from_bundle() {
    let temp = tempfile::tempdir().unwrap();
    let staging = temp.path().join("src_staging");
    let bundle_parent = temp.path().join("bundle_parent");
    std::fs::create_dir_all(&staging).unwrap();
    std::fs::create_dir_all(&bundle_parent).unwrap();

    let orig_data = b"cli merge dot regression payload";
    let src_path = staging.join("cli_dot.bin");
    std::fs::write(&src_path, orig_data).unwrap();

    let split_res = chunker_bin()
        .args([
            "split",
            src_path.to_str().unwrap(),
            "--output",
            bundle_parent.to_str().unwrap(),
            "--chunk-size",
            "1",
        ])
        .output()
        .unwrap();
    assert_eq!(split_res.status.code(), Some(0));

    let bundle = bundle_parent.join("cli_dot.bin.chunks");
    let expected_dest = bundle_parent.join("cli_dot.bin");
    assert_eq!(
        std::fs::symlink_metadata(&expected_dest)
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::NotFound
    );
    let pre_bundle = snapshot_cli_dir_entries(&bundle);

    let merge_res = chunker_bin()
        .current_dir(&bundle)
        .args(["merge", "."])
        .output()
        .unwrap();

    let expected_canon_dest = std::fs::canonicalize(&bundle_parent)
        .unwrap()
        .join("cli_dot.bin");
    assert_eq!(merge_res.status.code(), Some(0));
    assert!(
        merge_res.stderr.is_empty(),
        "expected empty stderr, got: {}",
        String::from_utf8_lossy(&merge_res.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&merge_res.stdout),
        format!("Merged file: {}\n", expected_canon_dest.display())
    );
    assert!(expected_dest.is_file());
    assert_eq!(read_file_bytes(&expected_dest), orig_data);
    assert_eq!(snapshot_cli_dir_entries(&bundle), pre_bundle);
    assert_eq!(read_file_bytes(&src_path), orig_data);
}

#[test]
fn test_cli_merge_dotdot_from_child() {
    let temp = tempfile::tempdir().unwrap();
    let staging = temp.path().join("src_staging");
    let bundle_parent = temp.path().join("bundle_parent");
    std::fs::create_dir_all(&staging).unwrap();
    std::fs::create_dir_all(&bundle_parent).unwrap();

    let orig_data = b"cli merge dotdot regression payload";
    let src_path = staging.join("cli_dotdot.bin");
    std::fs::write(&src_path, orig_data).unwrap();

    let split_res = chunker_bin()
        .args([
            "split",
            src_path.to_str().unwrap(),
            "--output",
            bundle_parent.to_str().unwrap(),
            "--chunk-size",
            "1",
        ])
        .output()
        .unwrap();
    assert_eq!(split_res.status.code(), Some(0));

    let bundle = bundle_parent.join("cli_dotdot.bin.chunks");
    let child = bundle.join("child");
    std::fs::create_dir_all(&child).unwrap();
    let expected_dest = bundle_parent.join("cli_dotdot.bin");
    assert_eq!(
        std::fs::symlink_metadata(&expected_dest)
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::NotFound
    );
    let pre_bundle = snapshot_cli_dir_entries(&bundle);
    let pre_child = snapshot_cli_dir_entries(&child);

    let merge_res = chunker_bin()
        .current_dir(&child)
        .args(["merge", ".."])
        .output()
        .unwrap();

    let expected_canon_dest = std::fs::canonicalize(&bundle_parent)
        .unwrap()
        .join("cli_dotdot.bin");
    assert_eq!(merge_res.status.code(), Some(0));
    assert!(
        merge_res.stderr.is_empty(),
        "expected empty stderr, got: {}",
        String::from_utf8_lossy(&merge_res.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&merge_res.stdout),
        format!("Merged file: {}\n", expected_canon_dest.display())
    );
    assert!(expected_dest.is_file());
    assert_eq!(read_file_bytes(&expected_dest), orig_data);
    assert_eq!(snapshot_cli_dir_entries(&bundle), pre_bundle);
    assert_eq!(snapshot_cli_dir_entries(&child), pre_child);
    assert_eq!(read_file_bytes(&src_path), orig_data);
}

#[test]
fn test_cli_merge_ordinary_relative_omitted_output_control() {
    let temp = tempfile::tempdir().unwrap();
    let staging = temp.path().join("src_staging");
    let bundle_parent = temp.path().join("bundle_parent");
    std::fs::create_dir_all(&staging).unwrap();
    std::fs::create_dir_all(&bundle_parent).unwrap();

    let orig_data = b"cli merge ordinary relative payload";
    let src_path = staging.join("cli_rel.bin");
    std::fs::write(&src_path, orig_data).unwrap();

    let split_res = chunker_bin()
        .args([
            "split",
            src_path.to_str().unwrap(),
            "--output",
            bundle_parent.to_str().unwrap(),
            "--chunk-size",
            "1",
        ])
        .output()
        .unwrap();
    assert_eq!(split_res.status.code(), Some(0));

    let bundle = bundle_parent.join("cli_rel.bin.chunks");
    let expected_dest = bundle_parent.join("cli_rel.bin");
    assert_eq!(
        std::fs::symlink_metadata(&expected_dest)
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::NotFound
    );
    let pre_bundle = snapshot_cli_dir_entries(&bundle);

    let merge_res = chunker_bin()
        .current_dir(&bundle_parent)
        .args(["merge", "cli_rel.bin.chunks"])
        .output()
        .unwrap();

    let expected_exact = Path::new(".").join("cli_rel.bin");
    assert_eq!(merge_res.status.code(), Some(0));
    assert!(merge_res.stderr.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&merge_res.stdout),
        format!("Merged file: {}\n", expected_exact.display())
    );
    assert!(expected_dest.is_file());
    assert_eq!(read_file_bytes(&expected_dest), orig_data);
    assert_eq!(snapshot_cli_dir_entries(&bundle), pre_bundle);
}

#[test]
fn test_cli_merge_bare_relative_output_file() {
    let temp = tempfile::tempdir().unwrap();
    let staging = temp.path().join("staging");
    let bundle_parent = temp.path().join("bundle_parent");
    let work_dir = temp.path().join("work_dir");
    std::fs::create_dir_all(&staging).unwrap();
    std::fs::create_dir_all(&bundle_parent).unwrap();
    std::fs::create_dir_all(&work_dir).unwrap();

    let orig_data = b"cli merge bare relative out.bin payload";
    let src_path = staging.join("bare_rel.bin");
    std::fs::write(&src_path, orig_data).unwrap();

    let split_res = chunker_bin()
        .args([
            "split",
            src_path.to_str().unwrap(),
            "--output",
            bundle_parent.to_str().unwrap(),
            "--chunk-size",
            "1",
        ])
        .output()
        .unwrap();
    assert_eq!(split_res.status.code(), Some(0));

    let bundle = bundle_parent.join("bare_rel.bin.chunks");
    let merge_res = chunker_bin()
        .current_dir(&work_dir)
        .args(["merge", bundle.to_str().unwrap(), "--output", "out.bin"])
        .output()
        .unwrap();

    assert_eq!(merge_res.status.code(), Some(0));
    assert!(merge_res.stderr.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&merge_res.stdout),
        "Merged file: out.bin\n"
    );
    assert_eq!(read_file_bytes(&work_dir.join("out.bin")), orig_data);
}

#[cfg(windows)]
mod drive_relative {
    use super::*;
    use std::fs;
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    fn run(cwd: &Path, args: &[&str], expected: &str) -> String {
        let mut child = chunker_bin()
            .current_dir(cwd)
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let start = Instant::now();
        while child.try_wait().unwrap().is_none() {
            if start.elapsed() > Duration::from_secs(30) {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("timed out: {args:?}");
            }
            std::thread::yield_now();
        }
        let output = child.wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(0), "{args:?}: {output:?}");
        assert!(output.stderr.is_empty(), "{output:?}");
        let text = String::from_utf8(output.stdout).unwrap();
        assert_eq!(text, expected);
        text
    }

    fn case(name: &str, lower: bool, explicit: bool) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let drive = windows_drive_letter_for_fixture(root);
        let drive = if lower {
            drive.to_ascii_lowercase()
        } else {
            drive
        };
        let input = format!("{drive}:{name}");
        let source = root.join(name);
        fs::write(&source, b"original").unwrap();
        let mut args = vec!["split", &input, "--chunk-size", "1"];
        let (location, spelling) = if explicit {
            fs::create_dir(root.join("out")).unwrap();
            args.extend(["--output", "out"]);
            (root.join("out"), format!(r"out\{name}.chunks"))
        } else {
            (root.to_owned(), format!("{drive}:{name}.chunks"))
        };
        let bundle = location.join(format!("{name}.chunks"));
        for suffix in ["", "Reused chunks: 1\n"] {
            let text = run(
                root,
                &args,
                &format!("Created bundle: {spelling}\n{suffix}"),
            );
            let reported = text
                .lines()
                .next()
                .unwrap()
                .strip_prefix("Created bundle: ")
                .unwrap();
            assert_eq!(read_file_bytes(&source), b"original");
            assert_eq!(fs::read_dir(root).unwrap().count(), 2);
            if explicit {
                assert_eq!(fs::read_dir(&location).unwrap().count(), 1);
            }
            assert_eq!(fs::read_dir(&bundle).unwrap().count(), 2);
            assert_eq!(
                chunker_core::load_manifest(&bundle)
                    .unwrap()
                    .original_file
                    .name,
                name
            );
            assert_eq!(read_file_bytes(&bundle.join("part-0000.chk")), b"original");
            run(
                root,
                &["verify", reported],
                &format!("Verified bundle: {spelling}\n"),
            );
        }
    }

    #[test]
    fn default_output() {
        case("hello.bin", false, false);
    }

    #[test]
    fn explicit_output() {
        case("hello.bin", false, true);
    }

    #[test]
    fn lowercase_unicode() {
        case("résumé 1.tar.gz", true, false);
        case("résumé 1.tar.gz", true, true);
    }

    #[test]
    fn ordinary_and_qualified_inputs() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let drive = windows_drive_letter_for_fixture(root);
        fs::create_dir(root.join("sub")).unwrap();
        fs::write(root.join("hello.bin"), b"root").unwrap();
        fs::write(root.join(r"sub\hello.bin"), b"nested").unwrap();
        for (i, input) in [
            "hello.bin".to_owned(),
            format!(r"{drive}:.\hello.bin"),
            root.join("hello.bin").to_str().unwrap().to_owned(),
            format!(r"{drive}:sub\hello.bin"),
            format!(r"{drive}:.\sub/hello.bin"),
        ]
        .iter()
        .enumerate()
        {
            let out = format!("out{i}");
            fs::create_dir(root.join(&out)).unwrap();
            run(
                root,
                &["split", input, "--output", &out],
                &format!("Created bundle: {out}\\hello.bin.chunks\n"),
            );
            let bytes = read_file_bytes(&root.join(out).join(r"hello.bin.chunks\part-0000.chk"));
            assert_eq!(bytes, if i < 3 { &b"root"[..] } else { &b"nested"[..] });
        }
    }
}

#[cfg(windows)]
fn windows_drive_letter_for_fixture(path: &Path) -> char {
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
fn test_cli_merge_windows_bare_drive_relative_from_bundle() {
    for (suffix_label, dot_suffix) in [("drive_colon", ""), ("drive_colon_dot", ".")] {
        let temp = tempfile::tempdir().unwrap();
        let staging = temp.path().join("src_staging");
        let bundle_parent = temp.path().join("bundle_parent");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::create_dir_all(&bundle_parent).unwrap();

        let filename = format!("cli_{suffix_label}.bin");
        let orig_data = format!("cli merge windows bare drive-relative {suffix_label} payload");
        let src_path = staging.join(&filename);
        std::fs::write(&src_path, orig_data.as_bytes()).unwrap();

        let split_res = chunker_bin()
            .args([
                "split",
                src_path.to_str().unwrap(),
                "--output",
                bundle_parent.to_str().unwrap(),
                "--chunk-size",
                "1",
            ])
            .output()
            .unwrap();
        assert_eq!(split_res.status.code(), Some(0));

        let bundle = bundle_parent.join(format!("{filename}.chunks"));
        let drive_letter = windows_drive_letter_for_fixture(&bundle);
        let bundle_arg = format!("{drive_letter}:{dot_suffix}");

        let expected_dest = bundle_parent.join(&filename);
        assert_eq!(
            std::fs::symlink_metadata(&expected_dest)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::NotFound
        );
        let pre_bundle = snapshot_cli_dir_entries(&bundle);

        let merge_res = chunker_bin()
            .current_dir(&bundle)
            .args(["merge", &bundle_arg])
            .output()
            .unwrap();

        let expected_canon_dest = std::fs::canonicalize(&bundle_parent)
            .unwrap()
            .join(&filename);
        assert_eq!(
            merge_res.status.code(),
            Some(0),
            "merge `{bundle_arg}` failed; stderr: {}",
            String::from_utf8_lossy(&merge_res.stderr)
        );
        assert!(
            merge_res.stderr.is_empty(),
            "expected empty stderr for `{bundle_arg}`, got: {}",
            String::from_utf8_lossy(&merge_res.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&merge_res.stdout),
            format!("Merged file: {}\n", expected_canon_dest.display()),
            "wrong stdout destination for `{bundle_arg}`"
        );
        assert!(
            expected_dest.is_file(),
            "expected sibling output missing for `{bundle_arg}` at {}",
            expected_dest.display()
        );
        assert_eq!(read_file_bytes(&expected_dest), orig_data.as_bytes());
        assert_eq!(
            snapshot_cli_dir_entries(&bundle),
            pre_bundle,
            "bundle directory modified (output written inside bundle?) for `{bundle_arg}`"
        );
        assert_eq!(read_file_bytes(&src_path), orig_data.as_bytes());
    }
}
