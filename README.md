# Chunker

**Split large files into smaller parts, verify them, and put them back together.** Chunker is an open-source desktop app and CLI. It creates a `.chunks` folder with the parts and a manifest. Verify and Merge check each chunk and the whole file against the manifest’s BLAKE3 hashes.

**[Download Chunker](https://github.com/Yashdate-1199/chunker/releases/latest)** · [Desktop quick start](#try-the-desktop-app) · [CLI quick start](#cli-quick-start)

![Chunker on Windows showing a completed split with four of four chunks and a 1 MiB chunk size](assets/screenshots/chunker-split-multichunk-windows.png)

*Chunker on Windows after a resumed split. The app checked and reused all four chunks.*

## 10 GiB benchmark

The v0.2.0 Windows CLI processed a **10 GiB file in 21 chunks** with a 500 MiB chunk size. These are medians from three runs per operation on one Windows 11 NVMe system with unmanaged filesystem caching.

| Operation | Throughput | Peak process memory |
| --- | ---: | ---: |
| Split | 111.01 MiB/s | 3.75 MiB |
| Verify | 558.85 MiB/s | 1.72 MiB |
| Merge | 92.36 MiB/s | 1.75 MiB |

Chunker streams file data with 1 MiB I/O buffers. Manifest memory grows with the number of chunks. [Full benchmark, raw data, and measurement scope](docs/benchmarks/v0.2.0-windows-cli.md)

## Downloads

The [latest release page](https://github.com/Yashdate-1199/chunker/releases/latest) has the desktop installers, `SHA256SUMS`, and installation steps.

| Platform | Installer |
| --- | --- |
| Windows x64 | NSIS setup (.exe) |
| Ubuntu x86-64 | Debian package (.deb) |
| Linux x86-64 | AppImage |
| macOS Apple Silicon | Disk image (.dmg) |

Check your download against `SHA256SUMS` on the release page. The v0.2.0 packages are **unsigned**. The v0.2.0 Apple Silicon DMG is **unnotarized** and has yet to be tested on a Mac.

## Try the desktop app

1. Open **Split** and choose a file. To see several chunks with a small sample, use a 3 MiB file and set the chunk size to **1 MiB**. Click **Split file** to create the `.chunks` folder.
2. Open **Verify**, choose the `.chunks` folder, and click **Verify bundle**. This checks the bundle without modifying it.
3. Open **Merge**, choose the same bundle, and use **Save as…** to restore the file to a new name such as `restored.bin`.

<details>
<summary>See Verify and Merge on Windows</summary>

![Chunker in dark mode with all four chunks verified](assets/screenshots/chunker-verify-multichunk-windows.png)

![Chunker in dark mode showing the completed merge of the four-chunk bundle](assets/screenshots/chunker-merge-multichunk-windows.png)

</details>

For an independent check on Windows, run this PowerShell block from the folder containing the original `sample.bin` and `restored.bin`. Substitute your own filenames if needed.

```powershell
& {
    $original = (Get-FileHash -Algorithm SHA256 -LiteralPath .\sample.bin -ErrorAction Stop).Hash
    $restored = (Get-FileHash -Algorithm SHA256 -LiteralPath .\restored.bin -ErrorAction Stop).Hash

    if ($original -match '^[0-9A-Fa-f]{64}$' -and
        $restored -match '^[0-9A-Fa-f]{64}$' -and
        $original -eq $restored) {
        'MATCH'
    } else {
        'MISMATCH'
    }
}
```

## CLI quick start

With `chunker` installed and `archive.iso` in the current folder, run:

```text
chunker split archive.iso
chunker verify archive.iso.chunks
chunker merge archive.iso.chunks --output restored.iso
```

Use `--chunk-size <MiB>` to change the default of `500 MiB`. The minimum is `1 MiB`. Keep `manifest.json` and the numbered `part-*.chk` files together, and pass the bundle folder to Verify and Merge. Run `chunker --help` for the full command reference.

### Build or install the CLI from source

Run these from the repository root. The Cargo package is named `cli` and builds the `chunker` executable.

```text
cargo build --release -p cli --locked
cargo install --path cli --locked
```

The release build writes `target\release\chunker.exe` on Windows or `target/release/chunker` on Linux and macOS. The workspace pins Rust `1.100.1`. The core and CLI declare Rust `1.85` as their minimum supported version.

## File handling and limits

- **Keep the source file outside the generated `<filename>.chunks` folder.** If you select a symbolic link, also check that the file it points to is outside that folder. Split can remove or replace files it manages there. The published v0.2.0 app lacks the overlap check in the current source code. If unsure, choose a fresh output folder. Rerun the same split after an interruption to reuse the consecutive chunks that still match the source.
- **Verify is read-only.** It checks the manifest, chunk lengths, and BLAKE3 hashes.
- **Merge verifies before publishing.** It writes to a temporary file and renames it after verification. Replacing an existing destination requires explicit overwrite consent in the desktop app or `--force` in the CLI.

[File-handling guarantees and limitations](docs/LIMITATIONS.md) · [Tests and verification](docs/VERIFICATION.md)

## License

Chunker is licensed under the [GNU General Public License version 3 only](LICENSE).
