# Chunker file-handling guarantees and limitations

The desktop app and CLI share the Rust core. See the [README](../README.md) for downloads and quick starts. This page describes the current source. The [v0.2.0 release notes](https://github.com/Yashdate-1199/chunker/releases/tag/v0.2.0) describe the published app.

## File handling

- **Split input.** Keep the source and any file a symbolic link points to outside the generated `<filename>.chunks` folder. For example, `data.bin` can point to `data.bin.chunks/manifest.json.tmp` even if the link itself is outside the bundle. The published v0.2.0 app can delete that file during cleanup. Choose a fresh output folder if in doubt.
- **Overlap check in current source.** Split validates the name to store, checks that the input is a regular file and confirms that again after opening it. It then inspects the bundle. Before cleanup it compares the opened file with the existing manifest, numbered chunks (including surplus chunks) and eligible temporary files. It checks file identity, so two names for the same file, including hard links, can trigger a refusal. The CLI returns 2 on overlap or 1 if a required identity check fails. This check depends on the filesystem reporting consistent file identities. It cannot guarantee protection if paths or files change during the operation.
- **Default merge path spelling.** With no `--output`, merge restores beside the bundle. When the final retained component of the bundle path is `.` or `..`, the CLI prints a canonical absolute destination, including the Windows-only `\\?\` prefix when present. On Windows, a bare drive such as `D:` also resolves to its current directory before Merge chooses the parent. Ordinary named bundle paths keep their existing spelling. A bundle at a filesystem root requires `--output`. Windows trailing-dot and trailing-space name handling is outside this guarantee. A concurrent replacement of the bundle path between manifest validation and canonicalization can change the directory used for the default destination.
- **Choosing a Merge destination.** An existing output folder receives the filename stored in the manifest. A path ending in a separator requires an existing folder. On Windows, `D:restored.bin` is relative to drive D's current directory. Use `D:\restored.bin` for its root. For a network folder, include the share name, such as `\\server\share`. If the bundle itself is a drive or share root, give an explicit output.
- **Overwrite and links.** A directory or link to a directory at the final filename is refused, even with `--force`. A dangling symbolic link occupies the name. Where replacement is allowed, renaming over a symbolic link replaces the link itself. Merge also checks for attempts to overwrite the manifest or a chunk with `--force`. If the desktop app can only show an approximate result path, it labels it for display. That text cannot authorize an overwrite or supply the path for another operation.
- **Temporary files and directory sync.** Chunker writes to a temporary file ending in `.tmp`, syncs it with `sync_all()`, closes it and renames it. For an existing bundle, Split can prepare replacements in a staging directory inside the bundle. Each rename is separate. The old manifest can be removed before all replacements finish, so a failure can leave a partially updated bundle. On error, cancellation, or panic unwinding, the cleanup guard attempts to delete the temporary file it owns. On Linux, Merge then attempts to open and sync the destination parent directory (`.` for a bare relative filename): `EINVAL`, `ENOTSUP`, and `EOPNOTSUPP` on a confirmed directory succeed without a directory-durability claim, while other open, directory-check, or sync errors return an operational error while leaving the renamed file in place. Merge success on Windows and macOS carries no directory-sync guarantee. Split, manifest saves, and recovery do not sync the parent directory after rename.
- **Occupied temp names.** After inspection, Split cleans up ordinary files named `manifest.json.tmp` or exactly like a Chunker chunk with `.tmp` appended, such as `part-0009.chk.tmp` or `part-10000.chk.tmp`. Cleanup skips symbolic links and preserves lookalikes such as `part-notes.chk.tmp` and `part-9.chk`. Split refuses a linked bundle folder or a symbolic link in place of a managed chunk or manifest. When a writer creates a temporary file, it requires an unused name. If the OS reports `AlreadyExists`, Chunker says to remove the entry only if it is a leftover from an earlier run. Other failures use the OS diagnostic. A directory at the temp path can produce “Access denied” on Windows.
- **Concurrent writes.** Concurrent splits into the same bundle are unsupported. Without `--force`, merge checks the destination before writing and again before renaming. If another process creates the destination after the final check, whether rename replaces it depends on the platform.
- **Filenames.** Split requires a UTF-8 input path. On Windows, `D:hello.bin` reads from the current directory on D and stores only `hello.bin` in the manifest. Chunker rejects some names that Linux allows so bundles can be used on Windows. Examples include `notes?.txt`, reserved device names such as `CON.txt`, and names ending in a space or dot. Filesystem filename and path length limits still apply, including to the added `.chunks` and `.tmp` suffixes.
- **Memory and empty files.** Chunk payloads are streamed using fixed 1 MiB I/O buffers. Chunker enforces a 32 MiB (33,554,432-byte) limit on manifest JSON when loading, splitting, or saving atomically, with no override. Loading checks the opened file’s size before parsing and reads at most the limit plus one byte to detect overflow. Split checks the predicted size before changing the bundle, and atomic save enforces the limit while writing. The parsed manifest, including all chunk records, still lives in memory and can use more memory than the serialized JSON. Splitting a zero-byte file creates a manifest with zero chunks and the BLAKE3 hash of empty input. Merging that bundle restores a zero-byte file.
- **Forced-merge filename aliases.** The non-Windows bundle-member guard includes a `canonicalize` fallback for additional alias spellings. That branch has no runtime coverage from the reviewed Linux and macOS runs. On Windows, the guard permits an absent filename only when lookup returns raw OS error 2. An unused ordinary long output name inside the bundle can therefore be refused when Windows returns raw error 3.

## Verification, resume, and cancellation

### What verification checks

The Rust library in `core/` does the file work for both the CLI in `cli/` and the desktop app in `gui/src-tauri/`. Pass the bundle directory to Verify even for a zero-byte file. Rust callers can use `load_manifest` to inspect a manifest file directly. Both Verify and Merge validate the manifest, including its version, filenames, chunk sequence, sizes, and hash format. Chunk filenames are derived from their indexes. Before reading each chunk, Chunker checks its file size. As it reads, it checks for short or surplus data and computes both BLAKE3 hashes in one pass over the chunk data. Each chunk hash and the final whole-file hash must match the manifest. Merge writes to a temporary file and only renames it to the destination after these checks pass.

### Resuming a split

Run the same split command again after an interruption. Split rereads the source from byte zero. For each consecutive chunk already on disk, it checks the expected size and compares the bytes with the source while hashing. It keeps the matching prefix and writes from the first missing or different chunk onward. If the bytes differ, Split restores the saved whole-file hash state and rereads from the start of that chunk. A read error or a file that ends unexpectedly during comparison stops the operation.

For example, if the first two chunks match and the third is missing, split keeps the first two and prints `Reused chunks: 2` after the bundle path. If the source or chunk size changes, reuse follows the same size and byte checks using the new input and chunk boundaries. Split removes surplus chunk files beyond the new count.

**Keeping two backups.** Different files with the same filename can replace the same bundle. For example, splitting `photos/archive.iso` and `videos/archive.iso` into one output folder uses `archive.iso.chunks` for both. Choose separate output folders to keep both backups.

**Replacing an existing bundle.** Split needs the exact spelling of the existing bundle folder and permission to list the parent directory. Allow extra free space for replacement files while the old files are still present. Split makes its last cancellation check just before it starts installing the replacements. After that point, a first Ctrl+C cannot stop the switch. A failure can leave the bundle partially updated.

### Cancellation and exit codes

The first Ctrl+C requests cancellation. When the operation observes it, cleanup attempts to remove its active temporary file and the command exits with code 130. A second Ctrl+C requests a forced exit with code 130 and can leave a temporary file behind. Printing to stderr is best effort. Cancellation and forced exit can proceed even if neither notice appears.

```text
[!] Cancellation requested. Cleaning up active temporary files... (Press Ctrl+C again to force exit)
[!] Force exiting immediately.
```

| Exit code | Meaning | Examples |
| --- | --- | --- |
| 0 | Success | The command completed or displayed help. |
| 1 | Operational error | Missing input, corrupt bundle, insufficient disk space, an existing merge destination without `--force`, or unconfirmed Linux merge directory sync. |
| 2 | Usage error | Unknown flag, invalid chunk size, a Split input that overlaps a managed bundle file, or a regular file passed as the bundle to merge or verify. |
| 130 | Cancelled | The operation observed cancellation or a second Ctrl+C forced an exit. |

## Verification scope

- The [v0.1.0 cross-platform CI run](https://github.com/Yashdate-1199/chunker/actions/runs/46967084853) at `fdc96d1` passed formatting, Clippy, and workspace tests on Windows, Ubuntu, and macOS with Rust 1.85.0. Cargo reported 278, 252, and 252 passes respectively. These counts include 1, 5, and 2 tests that returned early because the runner lacked a required filesystem capability. See the [historical verification evidence](VERIFICATION.md#historical-ci).
- The [v0.2.0 Windows CLI benchmark](benchmarks/v0.2.0-windows-cli.md) measured throughput and peak process memory on one host. The 10 GiB benchmark used the CLI and checked exit codes, chunk counts, and restored length. An independent byte comparison at that size belongs to the separate [historical stress run](VERIFICATION.md#historical-stress-test).
- The [published release](https://github.com/Yashdate-1199/chunker/releases/tag/v0.2.0) records installed-app checks separately from CI packaging. Windows NSIS, Ubuntu Debian, and CachyOS AppImage were smoke-tested. The Apple Silicon DMG is unnotarized and macOS installed-app smoke remains unverified.
- Coverage for process signals and interactive console rendering varies by platform and terminal. Results from a single console or runner apply to that environment.

Compression, content-defined chunking, parallel chunk I/O, and encryption are outside the scope of v0.2.0.
