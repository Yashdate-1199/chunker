# How Chunker is tested

## Current checks

On Windows, Ubuntu and macOS, each [Check job](../.github/workflows/ci.yml) checks Rust formatting, runs Clippy and workspace tests, and reports native filesystem link results. It also runs the desktop UI and version validation tests. Each [Package job](../.github/workflows/package.yml) tests the installer validator, builds the desktop packages and inspects their contents. The [fuzz harness](../fuzz/README.md) has separate locked checks outside the root workspace.

On 19 December 2026, [CI](https://github.com/Yashdate-1199/chunker/actions/runs/50473030256) and [Package](https://github.com/Yashdate-1199/chunker/actions/runs/50473030280) passed at `e5d60eb`. Each platform passed 49 UI tests, six version tests and 38 installer tests. Windows ran 21 native link checks. Ubuntu and macOS ran 17 each.

After Split gained its source overlap check, [CI](https://github.com/Yashdate-1199/chunker/actions/runs/50503340521) and [Package](https://github.com/Yashdate-1199/chunker/actions/runs/50503340574) passed at `acee775`. The Split regression checks included 32 cases on Windows and 26 each on Ubuntu and macOS. See [file handling and limits](LIMITATIONS.md) for the scope of that protection.

Both revisions produced 0.2.0 test builds. Building and inspecting an installer does not establish that the installed app launches. The [published v0.2.0 release](https://github.com/Yashdate-1199/chunker/releases/tag/v0.2.0) records installed-app checks for Windows NSIS, Ubuntu Debian and CachyOS AppImage. Launching the Apple Silicon build on a Mac remains unverified.

## Historical CI

At `fdc96d1` the [Rust 1.85.0 run](https://github.com/Yashdate-1199/chunker/actions/runs/46967084853) passed formatting, Clippy and workspace tests. Cargo counted tests that returned early when a filesystem feature was unavailable.

| Runner | Reported passes | Early returns included in passes | Ignored |
| --- | ---: | ---: | ---: |
| Windows | 278 | 1 | 1 |
| Ubuntu | 252 | 5 | 1 |
| macOS | 252 | 2 | 1 |

## Historical stress test

On 3 December 2026, a separate Windows run at `c72850a` split 10 GiB (10,737,418,240 bytes) into 21 chunks. The restored file matched the input byte for byte.

The [v0.2.0 Windows CLI benchmark](benchmarks/v0.2.0-windows-cli.md) measured throughput and peak process memory. It checked exit codes, chunk counts and restored length. It did not repeat the independent byte comparison. The optional 10 GiB round-trip test stayed ignored in that workspace test run.
