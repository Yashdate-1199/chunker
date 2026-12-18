"""Portable Package checks. Add --native after a real build to test its readers."""

from contextlib import redirect_stdout
import errno
import hashlib
import io
import os
from pathlib import Path
import plistlib
import re
import shutil
import stat
import struct
import subprocess
import sys
import tarfile
import tempfile
import textwrap
import unittest
from unittest.mock import Mock, call, patch
import zipfile

import validate_installers as v


ROOT = Path(__file__).resolve().parents[1]
WORKFLOW = ROOT / ".github/workflows/package.yml"
SCRIPT = ROOT / "scripts/validate_installers.py"
STAGING = """\
- name: Validate and stage installers
  shell: bash
  env:
    RUNNER_LABEL: ${{ matrix.os }}
    PLATFORM_NAME: ${{ steps.meta.outputs.platform }}
    RUST_TARGET: ${{ steps.rust.outputs.target }}
    RUST_ARCH: ${{ steps.rust.outputs.arch }}
    FULL_SHA: ${{ steps.meta.outputs.full_sha }}
    SHORT_SHA: ${{ steps.meta.outputs.short_sha }}
    APP_VERSION: ${{ steps.meta.outputs.app_version }}
    RUSTC_VERSION: ${{ steps.rust.outputs.rustc_version }}
    TAURI_CLI_VERSION: ${{ steps.tauri_cli.outputs.version }}
  run: |
    set -euo pipefail
    python -B scripts/test_validate_installers.py --native
    python -B scripts/validate_installers.py"""
UPLOAD = """\
- name: Upload validated package artifact
  uses: actions/upload-artifact@v6
  with:
    name: chunker-v${{ steps.meta.outputs.app_version }}-${{ steps.meta.outputs.platform }}-${{ steps.rust.outputs.arch }}-${{ steps.meta.outputs.short_sha }}
    path: ${{ runner.temp }}/artifact-stage/
    if-no-files-found: error
    retention-days: 14"""


class Workflow(unittest.TestCase):
    def check_contract(self, source):
        # Match this job's active, indentation-delimited steps. No general YAML parser.
        source = "\n".join(line for line in source.split("\n")
                           if line.strip() and not line.lstrip().startswith("#"))
        header, steps = source.split("\n    steps:\n")
        self.assertEqual(header[header.index("permissions:"):], """permissions:
  contents: read
jobs:
  package:
    name: Package (${{ matrix.os }})
    runs-on: ${{ matrix.os }}
    strategy:
      fail-fast: false
      matrix:
        os:
          - windows-latest
          - ubuntu-latest
          - macos-latest""")
        blocks = [textwrap.dedent(b) for b in re.split(r"\n(?=      - )", steps)]
        self.assertEqual(blocks[-2:], [STAGING, UPLOAD])
        self.assertEqual([b.partition("\n")[0] for b in blocks[-5:-2]], [
            "- name: Build Windows NSIS installer",
            "- name: Build Ubuntu deb and AppImage installers",
            "- name: Build macOS DMG installer",
        ])
        self.assertNotIn("artifact-stage", "\n".join(blocks[:-2]))
        self.assertEqual(sum("uses: actions/upload-artifact" in b for b in blocks), 1)
        rust, = [b for b in blocks[:-5] if "\n  id: rust\n" in b]
        self.assertIn("""  shell: bash
  env:
    RUNNER_LABEL: ${{ matrix.os }}
    PLATFORM_NAME: ${{ steps.meta.outputs.platform }}
  run: |
    set -euo pipefail""", rust)
        arch = '    arch="$(RUST_TARGET="$target_triple" python -B scripts/validate_installers.py --arch)"'
        self.assertIn(arch, rust.split("\n"))
        self.assertTrue(rust.endswith('      echo "target=$target_triple"\n'
                                      '      echo "arch=$arch"\n    } >> "$GITHUB_OUTPUT"'))
        self.assertNotRegex(rust, r"(?m)continue-on-error|^\s*if:|\|\||set \+e")
        self.assertEqual(rust.count("arch="), 3)
        self.assertIn('short_sha="$(git rev-parse --short=7 HEAD)"', steps)

    def test_package_workflow_enforces_fail_closed_staging_contract(self):
        source = WORKFLOW.read_text(encoding="utf-8")
        self.check_contract(source)
        for original, changed in (
            (" --native", " --native || true"),
            ("python -B scripts/test_", "# python -B scripts/test_"),
            ("python -B scripts/test_", "rm -rf \"$RUNNER_TEMP/artifact-stage\"\n          python -B scripts/test_"),
            ("Validate and stage installers", "Validate and stage installers\n        if: false"),
            ("Validate and stage installers", "Validate and stage installers\n        continue-on-error: true"),
            ("Upload validated package artifact", "Upload validated package artifact\n        if: always()"),
            ("fail-fast: false", "fail-fast: true"),
            ("RUST_ARCH: ${{ steps.rust.outputs.arch }}", "RUST_ARCH: x64"),
            ("contents: read", "contents: write"),
            ("retention-days: 14", "retention-days: 1"),
        ):
            with self.subTest(changed=changed):
                self.assertEqual(source.count(original), 1)
                with self.assertRaises(AssertionError):
                    self.check_contract(source.replace(original, changed))


def scratch():
    return Path(tempfile.mkdtemp(prefix="installer-test-"))


class Checks(unittest.TestCase):
    def reject(self, reason, function, *args, **kwargs):
        with self.assertRaises(v.Invalid) as failure:
            function(*args, **kwargs)
        self.assertEqual(str(failure.exception), reason)


class Readers(Checks):
    def run_child(self, code, limit=32, **kwargs):
        return v.run_tool([sys.executable, "-B", "-c", code], scratch(), limit, **kwargs)

    def test_darwin_exited_group_preserves_limit(self):
        events = Mock()
        child = events.child
        child.pid = 1765432
        child.stdout = io.BytesIO(b"x" * 33)
        child.stderr = io.BytesIO()
        child.poll.return_value = child.wait.return_value = 0
        events.killpg.side_effect = [PermissionError(errno.EPERM, "Operation not permitted"),
                                     ProcessLookupError(errno.ESRCH, "No such process")]
        with (patch.object(v, "WINDOWS", False),
              patch.object(v.sys, "platform", "darwin"),
              patch.object(v.signal, "SIGKILL", 9, create=True),
              patch.object(v.os, "killpg", events.killpg, create=True),
              patch.object(v.subprocess, "Popen", return_value=child),
              patch.object(v, "time") as clock):
            clock.monotonic.side_effect = [10, 11, 12, 13]
            self.reject("stdout exceeds 32 bytes", v.run_tool, ["fake-reader"], scratch(), 32)
        self.assertTrue(child.stdout.closed and child.stderr.closed)
        self.assertEqual(events.mock_calls, [
            call.killpg(child.pid, 9), call.child.poll(), call.child.wait(timeout=4),
            call.killpg(child.pid, 0),
        ])

    def test_group_permission_failure_remains_visible(self):
        denied = PermissionError(errno.EPERM, "stop denied")
        missing = ProcessLookupError(errno.ESRCH, "group gone")
        problem = f"[Errno {errno.EPERM}] stop denied"
        check = PermissionError(errno.EPERM, "check denied")
        other = PermissionError(errno.EACCES, "access denied")
        cases = (
            # name, OS, stop result, poll, signal-zero result, timeout, open pipe, failure
            ("live", "darwin", denied, None, None, False, False, problem),
            ("survivor", "darwin", denied, 0, None, False, False,
             problem + ", process group still present"),
            ("unconfirmed", "darwin", denied, 1, check, False, False,
             problem + f", group check failed: [Errno {errno.EPERM}] check denied"),
            ("other OS", "linux", denied, 0, None, False, False, problem),
            ("other errno", "darwin", other, 0, None, False, False,
             f"[Errno {errno.EACCES}] access denied"),
            ("wait timeout", "darwin", denied, 0, None, True, False,
             problem + ", child still running"),
            ("unfinished drain", "darwin", denied, 0, missing, False, True, "pipe still open"),
            ("already gone", "darwin", missing, None, None, False, False, None),
        )
        for name, system, stop, status, probe, timeout, stuck, error in cases:
            with self.subTest(name=name):
                events = Mock()
                child = events.child
                child.pid = 1765432
                child.poll.return_value = status
                child.wait.return_value = 0
                if timeout:
                    child.wait.side_effect = subprocess.TimeoutExpired("reader", 4)
                events.killpg.side_effect = [stop, probe]
                workers = [Mock(), Mock()]
                workers[0].is_alive.return_value = stuck
                workers[1].is_alive.return_value = False
                with (patch.object(v, "WINDOWS", False),
                      patch.object(v.sys, "platform", system),
                      patch.object(v.signal, "SIGKILL", 9, create=True),
                      patch.object(v.os, "killpg", events.killpg, create=True),
                      patch.object(v, "time") as clock):
                    clock.monotonic.side_effect = [10, 11, 12, 16]
                    if error is None:
                        v.shutdown(child, workers, True)
                    else:
                        self.reject("reader shutdown failed: " + error, v.shutdown, child, workers, True)
                expected = [call.killpg(child.pid, 9)]
                if name not in ("other OS", "other errno", "already gone"):
                    expected.append(call.child.poll())
                expected.append(call.child.wait(timeout=4))
                if name in ("survivor", "unconfirmed", "unfinished drain"):
                    expected.append(call.killpg(child.pid, 0))
                self.assertEqual(events.mock_calls, expected)
                for worker, remaining in zip(workers, (3, 0)):
                    self.assertEqual(worker.mock_calls, [call.join(remaining), call.is_alive()])

    def test_reader_limits_and_stderr(self):
        self.assertEqual(self.run_child("import os; os.write(1,b'a'*32)"), b"a"*32)
        self.reject("stdout exceeds 32 bytes", self.run_child,
                    "import os; os.write(1,b'a'*33)")
        self.reject("stderr exceeds 131072 bytes", self.run_child,
                    "import sys; sys.stderr.buffer.write(b'e'*200000)", diagnostic=131072)
        self.reject("unexpected stderr: warning", self.run_child,
                    "import sys; sys.stderr.write('warning'); print('ok')")
        self.reject("reader exited 7: late", self.run_child,
                    "import sys; print('ok'); sys.stderr.write('late'); sys.exit(7)")
        # Finish stdout first, then expire the shared deadline with stderr
        # still held open. No assumption about process startup speed.
        with patch.object(v, "monotonic", side_effect=[0, 1, 61]):
            self.reject("reader exceeded 60 seconds", self.run_child,
                        "import os; r,w=os.pipe(); os.close(1); os.read(r,1)")
        out = scratch() / "data.tar"
        with out.open("xb") as f:
            self.assertIsNone(self.run_child("print('contents',end='')", spool=f))
        self.assertEqual(out.read_bytes(), b"contents")

    def test_reader_group_cleanup(self):
        # The wrapper exits. Its child still owns both output descriptors.
        if os.name == "posix":
            self.reject("stderr exceeds 8 bytes", self.run_child, """
import os
r,w = os.pipe()
if os.fork():
    os._exit(0)
os.close(w)
os.read(r,1)
os.write(2, b'overflow!')
r,w = os.pipe()
os.read(r,1)
""", diagnostic=8)
        else:
            with patch.object(subprocess, "Popen", wraps=subprocess.Popen) as start:
                self.assertEqual(self.run_child("pass"), b"")
                self.assertEqual(start.call_args.args[0][0], sys.executable)
                self.assertFalse(start.call_args.kwargs.get("shell"))
                self.assertIs(start.call_args.kwargs["stdin"], subprocess.DEVNULL)

    def test_bounded_reads_and_late_failure(self):
        class Limited(io.BytesIO):
            def read(self, n):
                if len(requests) >= 2:
                    raise AssertionError("unexpected third read")
                requests.append(n)
                return super().read(n)

        requests = []
        events = v.queue.Queue()
        output = io.BytesIO()
        v.drain(Limited(b"x"*65540), "stdout", output, 65539, events)
        self.assertEqual(requests, [65536, 4])
        self.assertEqual(str(events.get_nowait()), "stdout exceeds 65539 bytes")
        self.assertEqual(output.tell(), 65536)
        with (scratch() / "data.tar").open("xb") as spool:
            self.reject("reader exited 9: failed", self.run_child,
                        "import sys; print('tar',end=''); sys.stderr.write('failed'); sys.exit(9)",
                        spool=spool)
            self.assertEqual(spool.tell(), 3)

    def test_missing_reader_and_restricted_environment(self):
        with patch.object(Path, "is_file", return_value=False):
            self.reject("missing trusted 7-Zip reader", v.resolve_tool, "7-Zip")
        with patch.dict(os.environ, {"PATH": ".", "PYTHONPATH": ".", "LD_PRELOAD": "x"}):
            env = v.tool_environment(scratch())
            self.assertNotIn("LD_PRELOAD", env)
            self.assertNotIn("PYTHONPATH", env)
            self.assertNotIn(".", env["PATH"].split(os.pathsep))


APP = "usr/bin/chunker-gui"
DESKTOP = "usr/share/applications/Chunker.desktop"
BUNDLE = "Chunker/Chunker.app"
PLIST = BUNDLE + "/Contents/Info.plist"
MAC = BUNDLE + "/Contents/MacOS/chunker-gui"
EXE = "chunker-gui.exe"


def changed(data, pos, fmt, value):
    result = bytearray(data)
    struct.pack_into("<" + fmt, result, pos, value)
    return bytes(result)


def pe(x86=False):
    data = bytearray(512)
    data[:2] = b"MZ"
    struct.pack_into("<I", data, 60, 64)
    struct.pack_into("<4sHH12xHHH", data, 64, b"PE\0\0", 332 if x86 else 34404,
                     1, 224 if x86 else 240, 2, 267 if x86 else 523)
    struct.pack_into("<II", data, (312 if x86 else 328) + 16, 64, 448)
    return bytes(data)


def elf(launcher=False):
    # Identical table at [128,192), different location of file-backed data.
    data = bytearray(224)
    ident = b"\x7fELF\x02\x01\x01\0" + (b"AI\x02" if launcher else b"")
    struct.pack_into("<16sHHIQQQIHHHHHH", data, 0, ident, 3, 62, 1, 0, 64, 128,
                     0, 64, 56, 1, 64, 1, 0)
    offset = 120 if launcher else 216
    struct.pack_into("<IIQQQQQQ", data, 64, 1, 5, offset, 0, 0, 8, 8, 1)
    struct.pack_into("<IIQQQQ", data, 128, 0, 1, 0, 0, offset, 8)
    if launcher:
        data[192:196] = b"hsqs"
        data[120:124] = b"hsqs"
    return bytes(data)


def macho():
    data = bytearray(128)
    struct.pack_into("<6I", data, 0, 0xfeedfacf, 0x100000c, 0, 2, 1, 72)
    struct.pack_into("<II32xQQ", data, 32, 25, 72, 0, 128)
    return bytes(data)


class Binaries(Checks):
    def test_setup_and_inner_machine(self):
        for x86 in (True, False):
            v.check_pe(io.BytesIO(pe(x86)), setup=True)
        v.check_pe(io.BytesIO(pe()))
        self.reject("chunker-gui.exe: expected x64 PE32+", v.check_pe, io.BytesIO(pe(True)))

    def test_pe_structure_and_library_bit(self):
        for setup, label in ((True, "setup"), (False, EXE)):
            for pos, fmt, val, reason in (
                (86, "H", 0x2002, "expected executable, not DLL"),
                (86, "H", 0, "expected executable, not DLL"),
                (60, "I", 512, "invalid PE header"),
                (64, "I", 1, "invalid PE signature"),
                (70, "H", 0, "invalid PE sections"),
                (70, "H", 20, "invalid PE sections"),
                (344, "I", 65, "invalid PE section data"),
                (344, "I", 0, "missing PE section data"),
            ):
                self.reject(f"{label}: {reason}", v.check_pe,
                            io.BytesIO(changed(pe(), pos, fmt, val)), setup=setup)
        self.reject("chunker-gui.exe: expected x64 PE32+", v.check_pe,
                    io.BytesIO(changed(pe(), 88, "H", 267)))

    def test_elf_launcher_vs_inner_bounds(self):
        self.assertEqual(v.check_elf(io.BytesIO(elf(True)), launcher=True), 192)
        v.check_elf(io.BytesIO(elf()))
        for launcher, pos, fmt, val, reason in (
            (True, 18, "H", 183, "expected x64 executable"),
            (True, 8, "I", 0, "expected Type 2 AppImage"),
            (True, 192, "I", 0, "expected SquashFS at 192"),
            (True, 40, "Q", 0, "invalid ELF section table"),
            (True, 58, "H", 56, "invalid ELF section table"),
            (True, 60, "H", 2, "invalid ELF section table"),
            (True, 72, "Q", 185, "invalid ELF segment"),
            (True, 152, "Q", 185, "invalid ELF section"),
            (False, 72, "Q", 217, "invalid ELF segment"),
            (False, 152, "Q", 217, "invalid ELF section"),
            (False, 54, "H", 55, "invalid ELF program table"),
            (False, 64, "I", 2, "no file-backed ELF load segment"),
            (False, 16, "H", 1, "expected x64 executable"),
            (False, 18, "H", 183, "expected x64 executable"),
            (False, 5, "B", 2, "expected little-endian ELF64"),
        ):
            label = "launcher" if launcher else APP
            self.reject(f"{label}: {reason}", v.check_elf,
                        io.BytesIO(changed(elf(launcher), pos, fmt, val)), launcher=launcher)
        v.check_elf(io.BytesIO(changed(changed(elf(), 132, "I", 8), 152, "Q", 300)))

    def test_macho_commands_and_bounds(self):
        v.check_macho(macho())
        for pos, val, reason in (
            (0, 0, "expected thin ARM64 Mach-O executable"),
            (4, 0x1000007, "expected thin ARM64 Mach-O executable"),
            (12, 6, "expected thin ARM64 Mach-O executable"),
            (16, 2, "invalid load commands"), (20, 112, "invalid load commands"),
            (20, 80, "invalid load commands"), (36, 4, "invalid load commands"),
            (32, 1, "missing file-backed 64-bit segment"),
            (80, 129, "invalid segment"),
        ):
            self.reject(f"{MAC}: {reason}", v.check_macho, changed(macho(), pos, "I", val))


def header(kind):
    text = f"--\nPath = package\nType = {kind}\n"
    if kind == "Dmg":
        text += ("Comment = \n{\nType = zip\n--\n}\n----\nPath = 4.hfs\nSize = 23\n"
                 "--\nPath = 4.hfs\nType = HFS\n")
    if kind == "SquashFS":
        text += "Offset = 192\n"
    return text + "\n----------\n"


def entry(name, size="", mode=""):
    result = f"Path = {name}\nSize = {size}\n"
    if mode:
        result += f"Folder = {'+' if mode.startswith('d') else '-'}\nMode = {mode}\n"
    return result + "\n"


def listing(kind, members):
    text = header(kind)
    if kind == "Dmg":
        text += entry("Chunker/.HFS+ Private Directory Data\r", mode="dr-xr-xr-t")
        text += entry("Chunker/Applications", 13, "lrwxrwxrwx")
    folders = set()
    for name, data in members.items():
        parts = name.split("/")
        for count in range(1, len(parts)):
            parent = "/".join(parts[:count])
            if parent not in folders:
                text += entry(parent, mode="drwxr-xr-x")
                folders.add(parent)
        if kind == "Nsis":
            text += entry(name)
        else:
            mode = "-rw-r--r--" if name in (PLIST, DESKTOP) else "-rwxr-xr-x"
            text += entry(name, len(data), mode)
    return text


def listing_bytes(text):
    return text.replace("/", os.sep).replace("\n", os.linesep).encode()


class Simulated:
    """Scripted tool output, retaining literal command arguments and ordering."""
    def __init__(self, kind, members):
        self.members = members
        self.text = listing(kind, members)
        self.calls = []
        self.resources = b"Chunker\n0.2.1\n"

    def __call__(self, tool, args, limit, **kwargs):
        self.calls.append((tool, args, limit, kwargs))
        if tool == "pwsh":
            return self.resources
        if args[0] == "l":
            return listing_bytes(self.text)
        return self.members[args[-1].replace(os.sep, "/")]


def mac_members():
    return {PLIST: plistlib.dumps(dict(CFBundleIdentifier="com.huntr6420.chunker",
                                        CFBundleShortVersionString="0.2.1",
                                        CFBundleExecutable="chunker-gui")), MAC: macho()}


def linux_members():
    return {"AppRun": b"run", DESKTOP: b"[Desktop Entry]\nName=Chunker\nExec=chunker-gui\n",
            APP: elf()}


class Archives(Checks):
    def test_listing_boundaries(self):
        for windows in (False, True):
            text = listing("Dmg", mac_members())
            with patch.object(v, "WINDOWS", windows):
                data = text.replace("/", "\\" if windows else "/").replace(
                    "\n", "\r\n" if windows else "\n").encode()
                _, members = v.parse_listing(data, "Dmg")
                self.assertIn("chunker/.hfs+ private directory data\r", members)
                wrong = data.replace(b"Chunker\\Chunker.app" if windows else b"Chunker/Chunker.app",
                                     b"Chunker/Chunker.app" if windows else b"Chunker\\Chunker.app")
                self.reject("unexpected archive separator", v.parse_listing, wrong, "Dmg")
        text = listing("SquashFS", linux_members())
        for bad, error in (
            ("WARNINGS:\n" + text, "7-Zip warning or error"),
            (text.replace("----------", "----\nPath = inner\n----------"), "unexpected archive layer"),
            (text + "--\nType = Nsis\n", "unexpected archive layer"),
            (text.replace("Type = SquashFS", "Type = zip"), "expected SquashFS, got zip"),
            (text.replace("Offset = 192", "Offset = 192\nOffset = 192"), "duplicate listing field: Offset"),
            (text.replace("Path = AppRun", "Path = AppRun\t"), "unsafe archive path: AppRun\t"),
            (text.replace("Folder = -", "unexpected"), "malformed listing field"),
            (text.replace("Path = AppRun", "Path = AppRun\nType = SquashFS"),
             "AppRun: unexpected member type field"),
        ):
            self.reject(error, v.parse_listing, listing_bytes(bad), "SquashFS")
        with self.assertRaises(UnicodeDecodeError):
            v.parse_listing(b"\xff", "Dmg")

    def test_member_kind_and_size_before_extraction(self):
        path = scratch() / "test.AppImage"
        path.write_bytes(elf(True))
        for old, new, error in (
            ("-rwxr-xr-x", "-rw-r--r--", "AppRun: expected executable"),
            ("-rw-r--r--", "lrwxrwxrwx", f"{DESKTOP}: expected regular file"),
            ("drwxr-xr-x", "-rwxr-xr-x", "usr: expected directory"),
            ("Size = 3\n", "Size = 67108865\n", "AppRun: invalid size"),
            ("Path = AppRun", "Path = AppRun\nSymbolic Link = a", "AppRun: unexpected link"),
        ):
            reader = Simulated("SquashFS", linux_members())
            reader.text = reader.text.replace(old, new, 1)
            self.reject(error, v.check_appimage, path, reader)
            self.assertEqual(len(reader.calls), 1)

    def test_listing_and_exact_member_selection(self):
        reader = Simulated("Dmg", mac_members())
        v.check_dmg(Path("a.dmg"), "0.2.1", reader)
        self.assertEqual([c[1] for c in reader.calls], [
            ["l", "-slt", "-sccUTF-8", "--", Path("a.dmg")],
            *[["x", "-so", "-ssc", "-spd", "--", Path("a.dmg"), n.replace("/", os.sep)]
              for n in (PLIST, MAC)]])
        original = reader.text
        for edit, reason in (
            (original + entry(MAC, 128, "-rwxr-xr-x"), f"{MAC}: expected one exact member"),
            (original + entry(MAC.replace("chunker-gui", "CHUNKER-GUI"), 128, "-rwxr-xr-x"),
             f"{MAC}: expected one exact member"),
            (original.replace("Type = Dmg", "Type = zip").replace("Type = zip\n--", "Type = Dmg\n--"),
             "expected Dmg, got zip"),
            (original + "Warnings: 1\n", "7-Zip warning or error"),
            (original.replace("Type = Dmg", "Type = Dmg\nErrors = Bad"), "7-Zip warning or error"),
            (original.replace("Type = Dmg", "Type = Dmg\nType = Dmg"), "duplicate listing field: Type"),
            (original.replace("\n}\n", "\n"), "unterminated listing comment"),
            (original.replace("Mode = -rwx", "Mode = lrwx"), f"{MAC}: expected regular file"),
            (original.replace("Mode = -rwx", "Hard Link = bad\nMode = -rwx"), f"{MAC}: unexpected link"),
            (original.replace("Path = Chunker\n", "Path = Chunker\nSymbolic Link = bad\n"),
             "Chunker: unexpected link"),
            (original.replace("Mode = -rwxr-xr-x", "Mode = -rw-r--r--"), f"{MAC}: expected executable"),
            (original.replace("Size = 128", "Size = -1"), f"{MAC}: invalid size"),
            (original + entry("Chunker/Other.app", mode="drwxr-xr-x"), "expected only Chunker/Chunker.app"),
        ):
            reader.calls.clear()
            reader.text = edit
            self.reject(reason, v.check_dmg, Path("a.dmg"), "0.2.1", reader)
            self.assertEqual(len(reader.calls), 1)
        reader.text = original
        for length in (0, 127, 129):
            reader.members[MAC] = b"x"*length
            self.reject(f"{MAC}: expected 128 bytes, got {length}", v.check_dmg,
                        Path("a.dmg"), "0.2.1", reader)

    def test_dmg_requires_nested_hfs(self):
        reader = Simulated("Dmg", mac_members())
        for bad in (reader.text.replace("Type = HFS", "Type = GPT"),
                    "--\nPath = disk\nType = Dmg\n----------\n" + entry("4.hfs")):
            reader.text = bad
            self.reject("expected nested HFS in Dmg", v.check_dmg, Path("a"), "0.2.1", reader)
        self.assertEqual([c[1][0] for c in reader.calls], ["l", "l"])

    def test_foreign_zip_dmg_diagnostics(self):
        for warning, reason in (("", "expected Dmg, got zip"),
                                ("Open WARNING: Cannot open the file as [Dmg] archive\n",
                                 "7-Zip warning or error")):
            reader = Simulated("Dmg", mac_members())
            reader.text = ("--\nPath = foreign.dmg\n" + warning + "Type = zip\n\n----------\n"
                           "Path = misleading\nSize = 10\nComment = \nCRC = 7E1B8296\n\n")
            self.reject(reason, v.check_dmg, Path("foreign.dmg"), "0.2.1", reader)
            self.assertEqual(len(reader.calls), 1)

    def test_binary_plist_composite_diagnostic(self):
        value = [1]
        for _ in range(10):
            value = [value, value]
        data = plistlib.dumps({"CFBundleIdentifier": value}, fmt=plistlib.FMT_BINARY)
        reader = Simulated("Dmg", mac_members() | {PLIST: data})
        self.reject(f"{PLIST}: expected CFBundleIdentifier string, got list",
                    v.check_dmg, Path("a.dmg"), "0.2.1", reader)

    def test_dmg_internal_identity_and_processor(self):
        for key in ("CFBundleIdentifier", "CFBundleShortVersionString", "CFBundleExecutable"):
            members = mac_members()
            fields = plistlib.loads(members[PLIST])
            expected = fields[key]
            fields[key] = "wrong"
            members[PLIST] = plistlib.dumps(fields)
            self.reject(f"{PLIST}: expected {key}={expected}, got wrong", v.check_dmg,
                        Path("a"), "0.2.1", Simulated("Dmg", members))
        for data, reason in ((macho()[:24], "truncated Mach-O"),
                             (changed(macho(), 4, "I", 7), "expected thin ARM64 Mach-O executable")):
            reader = Simulated("Dmg", mac_members() | {MAC: data})
            self.reject(f"{MAC}: {reason}", v.check_dmg, Path("a"), "0.2.1", reader)

    def test_ambiguous_plist_and_invalid_nsis_mode(self):
        members = mac_members()
        key = b"<key>CFBundleExecutable</key>"
        members[PLIST] = members[PLIST].replace(key, key + b"<string>other</string>" + key)
        self.reject(f"{PLIST}: duplicate CFBundleExecutable", v.check_dmg, Path("a"), "0.2.1",
                    Simulated("Dmg", members))
        reader = Simulated("Nsis", {EXE: pe()})
        reader.text = header("Nsis") + entry(EXE, mode="lrwxrwxrwx")
        path = scratch() / "setup.exe"
        path.write_bytes(pe(True))
        self.reject(f"{EXE}: expected regular file", v.check_setup, path, "0.2.1", reader)

    def test_setup_metadata_and_embedded_app(self):
        path = scratch() / "setup.exe"
        path.write_bytes(pe(True))
        reader = Simulated("Nsis", {EXE: pe()})
        v.check_setup(path, "0.2.1", reader)
        self.assertEqual(reader.calls[0][3]["extra"], {"SETUP": str(path)})
        for data in (b"", b"\n0.2.1\n", b"Chunker\n0.2.0\n", b"Other\n0.2.1\n",
                     b"Chunker\n0.2.1\nChunker\n"):
            reader.resources = data
            self.reject("expected setup ProductName=Chunker and ProductVersion=0.2.1",
                        v.check_setup, path, "0.2.1", reader)
        for data, reason in ((pe(True), "expected x64 PE32+"), (b"", "expected nonempty data"),
                             (b"MZ", "invalid DOS header")):
            self.reject(f"{EXE}: {reason}", v.check_setup, path, "0.2.1",
                        Simulated("Nsis", {EXE: data}))
        for names in (["other"], ["bin/" + EXE], [EXE, EXE], [EXE.upper()]):
            reader = Simulated("Nsis", {EXE: pe()})
            reader.text = header("Nsis") + "".join(map(entry, names))
            self.reject(f"{EXE}: expected one exact member", v.check_setup, path, "0.2.1", reader)
            self.assertEqual(len(reader.calls), 2)

    def test_appimage_filesystem_and_members(self):
        path = scratch() / "x.AppImage"
        path.write_bytes(elf(True))
        reader = Simulated("SquashFS", linux_members())
        v.check_appimage(path, reader)
        reader.text = reader.text.replace("Offset = 192", "Offset = 120")
        self.reject("expected SquashFS offset 192, got 120", v.check_appimage, path, reader)
        for name in linux_members():
            reader = Simulated("SquashFS", linux_members())
            reader.text = reader.text.replace("Path = " + name + "\n", "Path = other\n")
            self.reject(f"{name}: expected one exact member", v.check_appimage, path, reader)
            self.assertEqual(len(reader.calls), 1)
        for data, reason in ((elf()[:16], "expected little-endian ELF64"),
                             (changed(elf(), 18, "H", 183), "expected x64 executable")):
            self.reject(f"{APP}: {reason}", v.check_appimage, path,
                        Simulated("SquashFS", linux_members() | {APP: data}))
        for data in (b"[Other]\nName=Chunker\nExec=chunker-gui\n",
                     b"[Desktop Entry]\nname=Chunker\nExec=chunker-gui\n",
                     linux_members()[DESKTOP] + b"Name=Chunker\n",
                     linux_members()[DESKTOP].replace(b"gui", b"gui %F")):
            self.reject(f"{DESKTOP}: expected unique Desktop Entry Name=Chunker and Exec=chunker-gui",
                        v.check_appimage, path, Simulated("SquashFS", linux_members() | {DESKTOP: data}))


FIELDS = b"Package: chunker\nVersion: 0.2.1\nArchitecture: amd64\n"


def tar(*entries):
    data = io.BytesIO()
    with tarfile.open(fileobj=data, mode="w") as archive:
        for name, payload, kind, mode in entries:
            item = tarfile.TarInfo(name)
            item.mode, item.type, item.size = mode, kind, len(payload)
            archive.addfile(item, io.BytesIO(payload))
    return data.getvalue()


DEB_APP = ("./" + APP, elf(), b"0", 0o755)


class Debian(Checks):
    def test_non_file_size_cannot_hide_late_member(self):
        for kind in (b"5", b"1", b"2"):
            member = tarfile.TarInfo("trick")
            member.type, member.size = kind, 512
            bad = tar(DEB_APP)[:1024] + member.tobuf() + tar((APP, b"", b"0", 0o755))
            with tarfile.open(fileobj=io.BytesIO(bad), mode="r:") as reference:
                self.assertEqual([i.name for i in reference], ["./" + APP, "trick", APP])
            self.reject("trick: expected zero size for directory or link", v.check_tar, io.BytesIO(bad))

    def test_debian_continuations(self):
        description = b"Description: main\n Package: fake\n\tVersion: 0.2.0\n"
        v.check_fields(description + FIELDS.lower(), "0.2.1")
        for bad, reason in (
            (description + FIELDS[17:], "expected Package=chunker, got None"),
            (FIELDS + b"vErSiOn: 0.2.1\n", "duplicate Version"),
            (FIELDS + b" more\n", "continued Architecture"),
            (FIELDS.replace(b"amd64", b""), "expected Architecture=amd64, got "),
            (FIELDS.replace(b"amd64", b"x64"), "expected Architecture=amd64, got x64"),
            (FIELDS.replace(b"0.2.1", b"0.2.0"), "expected Version=0.2.1, got 0.2.0"),
            (FIELDS.replace(b"chunker", b"wrong"), "expected Package=chunker, got wrong"),
        ):
            self.reject(reason, v.check_fields, bad, "0.2.1")

    def test_debian_late_entries(self):
        v.check_tar(io.BytesIO(tar(DEB_APP)))
        for kind in (b"0", b"1", b"2", b"5"):
            late = (APP, b"", kind, 0o755)
            self.reject(f"{APP}: duplicate tar member", v.check_tar, io.BytesIO(tar(DEB_APP, late)))
        self.reject("usr/bin: expected directory", v.check_tar,
                    io.BytesIO(tar(DEB_APP, ("usr/bin", b"", b"2", 0o755))))

    def test_debian_tar_integrity(self):
        for alias in ("/" + APP, "../" + APP, "././" + APP, "usr//bin/chunker-gui"):
            self.reject(f"unsafe tar path: {alias}", v.check_tar,
                        io.BytesIO(tar((alias, elf(), b"0", 0o755))))
        for entry_data, reason in (
            (("file", b"", b"0", 0o644), "missing tar member"),
            ((APP, b"", b"2", 0o755), "expected regular executable"),
            ((APP, elf(), b"0", 0o644), "expected regular executable"),
            ((APP, changed(elf(), 18, "H", 3), b"0", 0o755), "expected x64 executable"),
            ((APP, b"ELF", b"0", 0o755), "expected little-endian ELF64"),
        ):
            self.reject(f"{APP}: {reason}", v.check_tar, io.BytesIO(tar(entry_data)))
        data = tar(DEB_APP)
        for bad in (data[:1536], data + b"\0"*511 + b"x", data[:600]):
            self.reject("incomplete or malformed Debian tar", v.check_tar, io.BytesIO(bad))

    def test_late_tool_failure_prevents_tar_parse(self):
        def tool(name, args, limit, **kwargs):
            if args[0] == "--field":
                return FIELDS
            kwargs["spool"].write(tar(DEB_APP))
            raise v.Invalid("reader exited 5: corrupt")

        with patch.object(v, "check_tar") as parse:
            self.reject("reader exited 5: corrupt", v.check_deb, scratch() / "p", "0.2.1", tool)
            parse.assert_not_called()


TARGETS = {
    "Windows": ("windows", "x86_64-pc-windows-msvc", "x64", {"nsis": "x64-setup.exe"}),
    "Linux": ("ubuntu", "x86_64-unknown-linux-gnu", "x64",
              {"deb": "amd64.deb", "appimage": "amd64.AppImage"}),
    "macOS": ("macos", "aarch64-apple-darwin", "arm64", {"dmg": "aarch64.dmg"}),
}


def inputs(system, version="0.2.1"):
    root = scratch()
    platform, target, arch, suffixes = TARGETS[system]
    temp, build = root / "runner", root / "build"
    temp.mkdir()
    files = {}
    for folder, suffix in suffixes.items():
        path = build / "release/bundle" / folder / f"Chunker_{version}_{suffix}"
        path.parent.mkdir(parents=True)
        files[folder] = path
    env = dict(RUNNER_OS=system, RUNNER_LABEL=platform+"-latest", PLATFORM_NAME=platform,
               RUST_TARGET=target, RUST_ARCH=arch, RUNNER_TEMP=str(temp), CARGO_TARGET_DIR=str(build),
               FULL_SHA="abc12345"*5, SHORT_SHA="abc12345", APP_VERSION=version,
               RUSTC_VERSION="rustc 1.100.1", TAURI_CLI_VERSION="tauri-cli 2.13.0")
    return env, files, temp / "artifact-stage"


def fixture(system="Windows", version="0.2.1"):
    env, files, stage = inputs(system, version)
    for folder, path in files.items():
        path.write_bytes({"nsis": pe(True), "appimage": elf(True),
                          "deb": b"!<arch>\n", "dmg": b"image"}[folder])
    return env, files, stage


class Staging(Checks):
    def setUp(self):
        # Keep simulated validation messages out of the real Package log.
        self.enterContext(redirect_stdout(io.StringIO()))

    def test_target_and_metadata_before_inventory(self):
        for system, (platform, target, arch, _) in TARGETS.items():
            env, _, _ = fixture(system)
            self.assertEqual(v.architecture(env), arch)
        env, files, stage = fixture()
        for key, value, reason in (
            ("RUST_TARGET", "x86_64-pc-windows-gnu", "unsupported Rust target: x86_64-pc-windows-gnu"),
            ("RUNNER_OS", "Linux", "expected RUNNER_OS=Windows, got Linux"),
            ("PLATFORM_NAME", "ubuntu", "expected PLATFORM_NAME=windows, got ubuntu"),
            ("RUNNER_LABEL", "other", "expected RUNNER_LABEL=windows-latest, got other"),
            ("RUST_ARCH", "arm64", "expected RUST_ARCH=x64, got arm64"),
            ("CARGO_BUILD_TARGET", env["RUST_TARGET"], "expected unset CARGO_BUILD_TARGET"),
            ("APP_VERSION", "1.01.1", "expected stable ASCII APP_VERSION, got 1.01.1"),
            ("APP_VERSION", "1.1.１", "expected stable ASCII APP_VERSION, got 1.1.１"),
            ("SHORT_SHA", "abc123", "expected matching 7-40 digit SHORT_SHA, got abc123"),
            ("SHORT_SHA", "a123456", "expected matching 7-40 digit SHORT_SHA, got a123456"),
            ("FULL_SHA", "A"*40, "expected 40 lowercase hex digits for FULL_SHA"),
            ("RUSTC_VERSION", "unknown", "expected RUSTC_VERSION rustc 1.100.1"),
            ("TAURI_CLI_VERSION", "", "expected TAURI_CLI_VERSION tauri-cli 2.13.0"),
        ):
            with patch.object(v, "inventory") as inventory:
                self.reject(reason, v.stage, env | {key: value})
                inventory.assert_not_called()
                self.assertFalse(os.path.lexists(stage))

    def test_exact_names_and_inventory(self):
        for bad in ("Other_0.2.1_x64-setup.exe", "Chunker_0.2.0_x64-setup.exe",
                    "chunker_0.2.1_x64-setup.exe", "Chunker_0.2.1_x64-setup.exe.bak",
                    "Chunker_0.2.1_arm64-setup.exe", ".hidden", "copy.exe"):
            env, files, stage = fixture()
            path = files["nsis"]
            if bad in (".hidden", "copy.exe"):
                path.with_name(bad).write_bytes(b"x")
            else:
                path.rename(path.with_name(bad))
            with patch.object(v, "inspect_package") as inspect:
                self.reject(f"nsis: expected only {path.name}, got {bad}", v.stage, env)
                inspect.assert_not_called()
                self.assertFalse(stage.exists())
        for fault in ("missing", "empty", "folder", "directory"):
            env, files, stage = inputs("Windows")
            path = files["nsis"]
            reason = f"nsis: missing {path.name}"
            if fault == "empty":
                path.touch()
                reason = f"{path.name}: expected nonempty file"
            if fault == "folder":
                path.parent.rename(path.parent.with_name("other"))
                reason = f"missing directory: {path.parent}"
            if fault == "directory":
                path.mkdir()
                reason = f"{path.name}: expected regular file"
            self.reject(reason, v.stage, env)
            self.assertFalse(stage.exists())

    def test_versions_helpers_and_bad_disk_image(self):
        for version in ("0.2.0", "0.2.1"):
            env, files, stage = fixture("macOS", version)
            path = files["dmg"]
            for helper in ("bundle_dmg.sh", ".icon.icns", "extra.icns"):
                path.with_name(helper).touch()
            path.with_name("ignored").mkdir()
            sibling = path.parents[1] / "macos/Chunker.app/Contents/MacOS/chunker-gui"
            sibling.parent.mkdir(parents=True)
            sibling.write_bytes(macho())
            members = mac_members()
            members[PLIST] = members[PLIST].replace(b"0.2.1", version.encode())
            (sibling.parents[1] / "Info.plist").write_bytes(members[PLIST])
            actual = Path(env["CARGO_TARGET_DIR"]) / "release/bundle/macos/Chunker.app/Contents"
            self.assertEqual((actual / "MacOS/chunker-gui").read_bytes(), macho())
            self.assertEqual((actual / "Info.plist").read_bytes(), members[PLIST])
            reader = Simulated("Dmg", members | {MAC: b"bad"})
            with patch.object(v, "Tools", return_value=reader):
                self.reject(f"{path.name}: {MAC}: truncated Mach-O", v.stage, env)
                self.assertFalse(stage.exists())
            with patch.object(v, "Tools", return_value=Simulated("Dmg", members)):
                v.stage(env)
            self.assertEqual({p.name for p in stage.iterdir()}, {path.name, "SHA256SUMS", "BUILD_RECORD.txt"})
            self.assertEqual((stage / path.name).read_bytes(), b"image")

    def test_stage_and_input_links(self):
        env, files, stage = fixture("macOS")
        target = stage.parent / "destination"
        target.mkdir()
        (target / "keep").write_bytes(b"sentinel")
        if os.name == "nt":
            import _winapi
            def link(path):
                _winapi.CreateJunction(str(target), str(path))
        else:
            def link(path):
                path.symlink_to(target, target_is_directory=True)
        link(stage)
        moved = target.rename(stage.parent / "moved")
        self.reject("artifact-stage: expected absent destination", v.stage, env)
        self.assertTrue(os.path.lexists(stage))
        self.assertFalse(target.exists())
        self.assertEqual((moved / "keep").read_bytes(), b"sentinel")
        moved.rename(target)
        for which in ("helper", "folder", "unrelated", "temp", "build", "release"):
            env, files, stage = fixture("macOS")
            folder = files["dmg"].parent
            path = {"helper": folder / "icon.icns", "folder": folder,
                    "unrelated": folder / "other", "temp": stage.parent,
                    "build": folder.parents[2], "release": folder.parents[1]}[which]
            if path.exists():
                path.rename(path.with_name("saved"))
            link(path)
            self.reject(f"link or reparse point: {path}", v.stage, env)
            self.assertFalse(os.path.lexists(stage))
            self.assertEqual((target / "keep").read_bytes(), b"sentinel")

    def test_file_links_and_special_types(self):
        env, files, stage = inputs("Windows")
        path = files["nsis"]
        if os.name == "posix":
            path.symlink_to(stage)
            self.reject(f"link or reparse point: {path}", v.stage, env)
            env, files, stage = inputs("Windows")
            path = files["nsis"]
            os.mkfifo(path)
            self.reject(f"{path.name}: expected regular file", v.stage, env)
        else:
            with patch.object(Path, "lstat") as lookup:
                lookup.return_value.st_mode = stat.S_IFREG
                lookup.return_value.st_file_attributes = 0x400
                self.reject(f"link or reparse point: {path}", v.plain, path)
        self.assertFalse(os.path.lexists(stage))

    def test_stage_lookup_denied(self):
        env, files, stage = fixture()
        original = Path.lstat
        def deny(path):
            if path == stage:
                raise PermissionError("stage lookup denied")
            return original(path)
        with patch.object(Path, "lstat", deny), patch.object(v, "inventory") as inventory:
            with self.assertRaisesRegex(PermissionError, "^stage lookup denied$"):
                v.stage(env)
            inventory.assert_not_called()
        self.assertFalse(os.path.lexists(stage))

    def test_ubuntu_inventory_then_inspect_both_before_staging(self):
        env, files, stage = fixture("Linux")
        files["appimage"].with_name(".extra").touch()
        with patch.object(v, "transfer") as copy:
            self.reject("appimage: expected only Chunker_0.2.1_amd64.AppImage, got .extra", v.stage, env)
            copy.assert_not_called()
        for fail in (True, False):
            env, files, stage = fixture("Linux")
            calls = []
            app = linux_members()
            app[APP] = elf() + b"different"
            reader = Simulated("SquashFS", app)

            def tools(tool, args, limit, **kwargs):
                calls.append(args[0])
                self.assertFalse(stage.exists())
                if tool == "dpkg-deb":
                    if args[0] == "--field":
                        return FIELDS
                    self.assertEqual(limit, 256*1024*1024)
                    kwargs["spool"].write(tar(DEB_APP))
                elif fail:
                    raise v.Invalid("bad filesystem")
                else:
                    return reader(tool, args, limit, **kwargs)

            with patch.object(v, "Tools", return_value=tools):
                if fail:
                    self.reject(f"{files['appimage'].name}: bad filesystem", v.stage, env)
                    self.assertFalse(stage.exists())
                    self.assertEqual(calls, ["--field", "--fsys-tarfile", "l"])
                else:
                    v.stage(env)
                    self.assertEqual(calls, ["--field", "--fsys-tarfile", "l", "x", "x", "x"])
                    verify_stage(self, env, files, stage)

    def test_changed_copy(self):
        env, files, stage = fixture()
        original = files["nsis"]
        def alter(kind, path, version, tools):
            self.assertNotEqual(original, path)
            path.write_bytes(b"X"*512)
        with patch.object(v, "inspect_package", side_effect=alter):
            self.reject(f"{original.name}: inspected bytes changed", v.stage, env)
        self.assertEqual(original.read_bytes(), pe(True))
        self.assertFalse(stage.exists())

    def test_record_errors_and_existing_destinations(self):
        for fault in ("before", "empty", "late", "record", "extra", "tamper"):
            env, files, stage = fixture()
            sentinel = stage / "keep"
            if fault in ("before", "empty"):
                stage.mkdir()
                if fault == "before":
                    sentinel.write_bytes(b"KEEP")
            def write(directory, records):
                if fault == "record":
                    raise OSError("disk full")
                for name, data in records.items():
                    (directory / name).write_bytes(data)
                if fault == "late":
                    stage.mkdir()
                    sentinel.write_bytes(b"KEEP")
                if fault == "extra":
                    (directory / ".other").touch()
                if fault == "tamper":
                    (directory / "SHA256SUMS").write_bytes(b"wrong")
            reason = {"record": "writing package records: disk full", "extra": "unexpected staged file set",
                      "tamper": "SHA256SUMS: staged bytes changed"}.get(fault, "artifact-stage: expected absent destination")
            with patch.object(v, "inspect_package") as inspect, patch.object(v, "write_records", side_effect=write):
                self.reject(reason, v.stage, env)
                self.assertEqual(inspect.call_count, int(fault not in ("before", "empty")))
            if fault in ("before", "late"):
                self.assertEqual(sentinel.read_bytes(), b"KEEP")
                self.assertEqual(list(stage.iterdir()), [sentinel])
            elif fault == "empty":
                self.assertEqual(list(stage.iterdir()), [])
            else:
                self.assertFalse(stage.exists())


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def verify_stage(test, env, files, stage):
    system = env["RUNNER_OS"]
    notes = {
        "Windows": "Pending owner Windows smoke test (NSIS + WebView2 check).",
        "Linux": "Pending owner smoke test on Ubuntu (.deb) and CachyOS (.AppImage with literal trailing-space path check).",
        "macOS": "Pending owner smoke test on macOS (.dmg launch and Cmd+Q from idle and active operation).",
    }
    test.assertEqual({p.name for p in stage.iterdir()},
                     {p.name for p in files.values()} | {"SHA256SUMS", "BUILD_RECORD.txt"})
    sums = ""
    record = f"""Status: Built for owner smoke testing only; unsigned and unnotarized for release.
Install and launch checks: {notes[system]}
Commit SHA: {env['FULL_SHA']}
Runner label: {env['RUNNER_LABEL']}
Rust target triple: {env['RUST_TARGET']}
Rust version: {env['RUSTC_VERSION']}
Tauri CLI version: {env['TAURI_CLI_VERSION']}
Configured app version: {env['APP_VERSION']}
Validated installers:
"""
    for path in files.values():
        size, sha = path.stat().st_size, digest(path)
        test.assertEqual((stage / path.name).stat().st_size, size)
        test.assertEqual(digest(stage / path.name), sha)
        sums += f"{sha}  {path.name}\n"
        record += f"  - {path.name} ({size} bytes, sha256={sha})\n"
    for name, expected in (("SHA256SUMS", sums), ("BUILD_RECORD.txt", record)):
        if system == "Windows":
            expected = expected.replace("\n", "\r\n")
        test.assertEqual((stage / name).read_bytes(), expected.encode())


HOST = {"linux": "Linux", "darwin": "macOS", "win32": "Windows"}[sys.platform]


def command(env, *args):
    root = Path(env["RUNNER_TEMP"])
    with (root / "stdout").open("xb") as out, (root / "stderr").open("xb") as err:
        status = subprocess.run([sys.executable, "-B", SCRIPT, *args],
                                stdin=subprocess.DEVNULL, stdout=out, stderr=err,
                                cwd=root, env=env, timeout=600).returncode
    streams = []
    for name in ("stdout", "stderr"):
        with (root / name).open("rb") as stream:
            data = stream.read(65537)
            if len(data) > 65536:
                raise AssertionError(f"excess command {name}")
            streams.append(data)
    return status, *streams


class Command(Checks):
    def test_arch_command_and_target_override(self):
        for bad in (False, True):
            env, _, stage = inputs(HOST)
            env["CARGO_BUILD_TARGET"] = env["RUST_TARGET"] if bad else ""
            env.pop("RUST_ARCH")
            env = dict(os.environ) | env
            actual = command(env, "--arch")
            if bad:
                message = f"{env['PLATFORM_NAME']}: package validation failed: expected unset CARGO_BUILD_TARGET"
                self.assertEqual(actual, (1, b"", (message + os.linesep).encode()))
            else:
                self.assertEqual(actual, (0, TARGETS[HOST][2].encode(), b""))
            self.assertFalse(os.path.lexists(stage))

    def test_diagnostics_escape_and_bound(self):
        env, _, stage = inputs(HOST)
        env["APP_VERSION"] = "bad\n\x1b" + "x"*1000
        env["CARGO_BUILD_TARGET"] = ""
        code, out, err = command(dict(os.environ) | env)
        self.assertEqual((code, out), (1, b""))
        prefix = f"{env['PLATFORM_NAME']}: package validation failed: "
        reason = "expected stable ASCII APP_VERSION, got bad\n\x1b"
        expected = prefix + reason.replace("\n", "\\n").replace("\x1b", "\\x1b")
        self.assertEqual(err, (expected + "x"*(512-len(reason)) + os.linesep).encode())
        self.assertFalse(os.path.lexists(stage))


class NativeControl:
    """Run the real CLI with copies only, including the unaffected Linux file."""
    def test_real_packages_before_text_and_zip(self):
        env = dict(os.environ)
        self.assertEqual(env["RUNNER_OS"], HOST)
        v.metadata(env)
        actual = v.directory(Path(env["RUNNER_TEMP"]))
        build = v.directory(Path(env["CARGO_TARGET_DIR"]))
        version = env["APP_VERSION"]
        formats = TARGETS[HOST][3]
        originals = v.inventory(build, formats, version)
        cases = [(None, "control")] + [(kind, case) for kind in formats for case in ("text", "zip")]
        results = []
        for bad, case in cases:
            paths, files, stage = inputs(HOST, version)
            self.assertNotEqual(stage.parent.resolve(), actual.resolve())
            local = env | {k: paths[k] for k in ("RUNNER_TEMP", "CARGO_TARGET_DIR")}
            for kind, path in files.items():
                if kind != bad:
                    shutil.copyfile(originals[kind], path)
                    self.assertEqual(digest(path), digest(originals[kind]))
                elif case == "text":
                    path.write_bytes(b"not an installer\n")
                else:
                    with zipfile.ZipFile(path, "x") as archive:
                        archive.writestr({"nsis": EXE, "dmg": MAC}.get(kind, APP), b"misleading")
            code, out, err = command(local)
            boundary = "reader" if bad == "dmg" else "outer header" if bad else "real package"
            print(f"native {HOST} {bad or 'all'} {case} ({boundary}) exit={code}", flush=True)
            print(out.decode("ascii").replace("\r\n", "\n"), end="", flush=True)
            if case == "control":
                self.assertEqual((code, err), (0, b""), err)
                verify_stage(self, env, files, stage)
            else:
                self.assertEqual(code, 1)
                self.assertFalse(os.path.lexists(stage))
                prefix = f"{env['PLATFORM_NAME']}: package validation failed: {files[bad].name}: "
                print(err.decode("ascii").replace("\r\n", "\n"), end="", flush=True)
                if bad == "dmg" and case == "text":
                    self.assertRegex(err, re.escape(prefix.encode()) + rb"reader exited [1-9]\d*: ")
                elif bad == "dmg":
                    # Some readers warn about the misleading extension before
                    # reporting the actual ZIP type. Either must block staging.
                    self.assertIn(err, [(prefix + reason + os.linesep).encode() for reason in
                                        ("expected Dmg, got zip", "7-Zip warning or error")])
                else:
                    reason = {"nsis": "setup: invalid DOS header", "deb": "expected Debian ar archive",
                              "appimage": "launcher: expected little-endian ELF64"}[bad]
                    self.assertEqual(err, (prefix + reason + os.linesep).encode())
                if bad == "appimage":
                    self.assertIn(f"Inspected {files['deb'].name}: chunker ".encode(), out)
            results.append((bad, case))
        self.assertEqual(results, cases)


if __name__ == "__main__":
    if sys.argv[1:] == ["--native"]:
        class Native(NativeControl, unittest.TestCase):
            pass

        result = unittest.main(argv=sys.argv[:1], verbosity=2, exit=False).result
        sys.exit(0 if result.wasSuccessful() and not result.skipped else 1)
    unittest.main(verbosity=2)
