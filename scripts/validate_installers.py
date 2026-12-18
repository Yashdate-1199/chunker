"""Check native Chunker packages as data and publish one complete artifact directory."""

import errno
import hashlib
import io
import os
from pathlib import Path
import plistlib
import queue
import re
import signal
import stat
import struct
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
from time import monotonic


MIB = 1024 * 1024
LISTING = 8 * MIB
EXECUTABLE = 64 * MIB
TAR = 256 * MIB
WINDOWS = os.name == "nt"


class Invalid(Exception):
    """A required package property could not be established."""


def require(condition, message):
    if not condition:
        raise Invalid(message)


def safe(text):
    return str(text)[:512].encode("unicode_escape").decode("ascii")


def tool_environment(directory):
    env = {"TEMP": str(directory), "TMP": str(directory), "TMPDIR": str(directory)}
    if WINDOWS:
        system = os.environ["SystemRoot"]
        env.update(SystemRoot=system, WINDIR=system, PATH=system + r"\System32",
                   POWERSHELL_TELEMETRY_OPTOUT="1", PSModulePath="")
    else:
        env.update(PATH="/bin:/usr/bin", LC_ALL="C.UTF-8")
    return env


def resolve_tool(name):
    if WINDOWS:
        paths = {"7-Zip": [r"C:\Program Files\7-Zip\7z.exe", r"C:\Program Files\7-Zip\7zz.exe"],
                 "pwsh": [r"C:\Program Files\PowerShell\7\pwsh.exe"]}
        trusted = [Path(r"C:\Program Files")]
    elif sys.platform == "darwin":
        trusted = [Path("/opt/homebrew"), Path("/usr/local")]
        paths = {"7-Zip": [p / "bin" / f for p in trusted for f in ("7z", "7zz")]}
    else:
        trusted = [Path("/usr/bin"), Path("/usr/lib")]
        paths = {"7-Zip": ["/usr/bin/7zz", "/usr/bin/7z"], "dpkg-deb": ["/usr/bin/dpkg-deb"]}
    for path in map(Path, paths.get(name, [])):
        if path.is_file():
            real = path.resolve(strict=True)
            require(any(real.is_relative_to(root) for root in trusted) and os.access(real, os.X_OK),
                    f"untrusted {name} path: {real}")
            return path
    raise Invalid(f"missing trusted {name} reader")


def drain(pipe, name, sink, limit, events):
    """Only the worker owns and closes its pipe, even during shutdown."""
    remaining = limit
    try:
        with pipe:
            while block := pipe.read(min(65536, remaining + 1)):
                if len(block) > remaining:
                    raise Invalid(f"{name} exceeds {limit} bytes")
                require(sink.write(block) == len(block), f"short write of {name}")
                remaining -= len(block)
    except Exception as exc:
        events.put(Invalid(str(exc)))
    else:
        events.put(None)


def shutdown(child, workers, abort):
    end = time.monotonic() + 5
    problems = []
    if abort:
        check_group = False
        try:
            if WINDOWS:
                child.kill()
            else:
                # The launcher may already be gone while its children hold the pipes.
                os.killpg(child.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        except OSError as exc:
            problems.append(str(exc))
            # Darwin can report EPERM for a group containing only an exited,
            # unreaped reader. An exited leader alone says nothing about helpers.
            check_group = (not WINDOWS and sys.platform == "darwin"
                           and exc.errno == errno.EPERM and child.poll() is not None)
        try:
            child.wait(timeout=max(0, end - time.monotonic()))
        except subprocess.TimeoutExpired:
            problems.append("child still running")
        else:
            if check_group:
                try:
                    os.killpg(child.pid, 0)  # Probe only, never signal again after collection.
                except OSError as exc:
                    if exc.errno == errno.ESRCH:
                        problems.pop()  # The original EPERM is now accounted for.
                    else:
                        problems.append(f"group check failed: {exc}")
                else:
                    problems.append("process group still present")
    for worker in workers:
        worker.join(max(0, end - time.monotonic()))
        if worker.is_alive():
            problems.append("pipe still open")
    require(not problems, "reader shutdown failed: " + ", ".join(problems))


def run_tool(args, directory, limit, *, diagnostic=MIB, spool=None, extra=None):
    """Supervise both drains and process exit under the same absolute deadline."""
    deadline = monotonic() + 60
    stdout = spool if spool is not None else io.BytesIO()
    stderr = io.BytesIO()
    events = queue.Queue()
    workers = []
    child = subprocess.Popen(
        args, cwd=directory, env=tool_environment(directory) | (extra or {}),
        stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        bufsize=0, start_new_session=not WINDOWS,
    )
    complete = False
    try:
        for stream, sink, cap in (("stdout", stdout, limit), ("stderr", stderr, diagnostic)):
            worker = threading.Thread(target=drain, daemon=True,
                                      args=(getattr(child, stream), stream, sink, cap, events))
            worker.start()
            workers.append(worker)
        for _ in workers:
            remaining = deadline - monotonic()
            require(remaining > 0, "reader exceeded 60 seconds")
            error = events.get(timeout=remaining)
            if error:
                raise error
        status = child.wait(timeout=max(0, deadline - monotonic()))
        require(monotonic() <= deadline, "reader exceeded 60 seconds")
        problem = stderr.getvalue()[:512].decode("utf-8", "replace")
        require(status == 0, f"reader exited {status}: {problem}")
        require(not problem, f"unexpected stderr: {problem}")
        complete = True
    except (queue.Empty, subprocess.TimeoutExpired):
        raise Invalid("reader exceeded 60 seconds") from None
    finally:
        shutdown(child, workers, not complete)
    if spool is None:
        return stdout.getvalue()


class Tools:
    def __init__(self, directory):
        self.directory = directory
        self.paths = {}

    def __call__(self, name, args, limit=MIB, **kwargs):
        if name not in self.paths:
            path = resolve_tool(name)
            version_args = {"7-Zip": ["i"], "dpkg-deb": ["--version"], "pwsh": ["-Version"]}
            version = run_tool([path, *version_args[name]], self.directory, MIB)
            banner = version.decode("utf-8").strip().partition("\n")[0].strip()
            require(re.search(r"\d+\.\d+", banner), f"{name}: missing version")
            print(f"Reader: {safe(path)} ({safe(banner)})", flush=True)
            self.paths[name] = path
        return run_tool([self.paths[name], *args], self.directory, limit, **kwargs)


EXE = "chunker-gui.exe"
APP = "usr/bin/chunker-gui"
DESKTOP = "usr/share/applications/Chunker.desktop"
BUNDLE = "Chunker/Chunker.app"
PLIST = BUNDLE + "/Contents/Info.plist"
MAC = BUNDLE + "/Contents/MacOS/chunker-gui"


def at(stream, offset, count):
    stream.seek(offset)
    return stream.read(count)


def check_pe(stream, *, setup=False):
    label = "setup" if setup else EXE
    length = stream.seek(0, os.SEEK_END)
    dos = at(stream, 0, 64)
    require(len(dos) == 64 and dos[:2] == b"MZ", f"{label}: invalid DOS header")
    start = struct.unpack_from("<I", dos, 60)[0]
    require(64 <= start <= length - 26, f"{label}: invalid PE header")
    signature, machine, count, size, flags, magic = struct.unpack(
        "<4sHH12xHHH", at(stream, start, 26))
    require(signature == b"PE\0\0", f"{label}: invalid PE signature")
    require(flags & 2 and not flags & 0x2000, f"{label}: expected executable, not DLL")
    x64 = machine == 0x8664 and magic == 0x20b and size >= 112
    x86 = machine == 0x14c and magic == 0x10b and size >= 96
    require(x64 or (setup and x86), "setup: expected x86 PE32 or x64 PE32+" if setup
            else f"{EXE}: expected x64 PE32+")
    table = start + 24 + size
    end = table + 40 * count
    require(0 < count <= 96 and end <= length, f"{label}: invalid PE sections")
    backed = False
    for index in range(count):
        span, offset = struct.unpack("<II", at(stream, table + 40 * index + 16, 8))
        if span:
            require(end <= offset <= length - span, f"{label}: invalid PE section data")
            backed = True
    require(backed, f"{label}: missing PE section data")
    return "x64" if x64 else "x86"


def check_elf(stream, *, launcher=False):
    label = "launcher" if launcher else APP
    length = stream.seek(0, os.SEEK_END)
    head = at(stream, 0, 64)
    require(len(head) == 64 and head[:7] == b"\x7fELF\x02\x01\x01",
            f"{label}: expected little-endian ELF64")
    kind, cpu, version, ph, sh, size, ps, pn, ss, sn = struct.unpack_from(
        "<HHI8xQQ4xHHHHH", head, 16)
    require(kind in (2, 3) and cpu == 62 and version == 1 and size == 64,
            f"{label}: expected x64 executable")
    if launcher:
        require(head[8:11] == b"AI\x02", "launcher: expected Type 2 AppImage")
    # The embedded app can have data after its section table. Only the launcher
    # ends there, immediately before the appended SquashFS filesystem.
    end = sh + ss * sn
    if launcher or sh or sn:
        require(sh >= 64 and sn and ss == 64 and end <= length,
                f"{label}: invalid ELF section table")
    bound = end if launcher else length
    require(ph >= 64 and ps == 56 and 0 < pn < 65535 and ph + ps * pn <= bound,
            f"{label}: invalid ELF program table")
    loaded = False
    for index in range(pn):
        kind, offset, span, memory = struct.unpack("<I4xQ16xQQ", at(stream, ph + index * ps, 48))
        require(offset + span <= bound and (kind != 1 or span <= memory),
                f"{label}: invalid ELF segment")
        loaded |= kind == 1 and span > 0
    require(loaded, f"{label}: no file-backed ELF load segment")
    for index in range(sn):
        kind, offset, span = struct.unpack("<4xI16xQQ", at(stream, sh + index * ss, 40))
        require(kind == 8 or offset + span <= bound, f"{label}: invalid ELF section")
    if launcher:
        require(at(stream, end, 4) == b"hsqs", f"launcher: expected SquashFS at {end}")
        return end


def check_macho(data):
    require(len(data) >= 32, f"{MAC}: truncated Mach-O")
    magic, cpu, _, kind, count, size = struct.unpack_from("<6I", data)
    require((magic, cpu, kind) == (0xfeedfacf, 0x0100000c, 2),
            f"{MAC}: expected thin ARM64 Mach-O executable")
    pos, end = 32, 32 + size
    error = f"{MAC}: invalid load commands"
    require(0 < count <= size // 8 and end <= len(data), error)
    backed = False
    for _ in range(count):
        require(pos + 8 <= end, error)
        command, length = struct.unpack_from("<II", data, pos)
        require(length >= 8 and length % 8 == 0 and pos + length <= end, error)
        if command == 0x19:  # LC_SEGMENT_64
            require(length >= 72, error)
            offset, span, sections = struct.unpack_from("<QQ8xI", data, pos + 40)
            require(72 + 80 * sections == length and offset + span <= len(data),
                    f"{MAC}: invalid segment")
            backed |= span > 0
        pos += length
    require(pos == end, error)
    require(backed, f"{MAC}: missing file-backed 64-bit segment")


def listing_lines(data):
    # A literal CR ends one unrelated HFS directory name. Remove only framing.
    lines = iter(data.decode("utf-8").split("\n"))
    empty_comment = False
    for raw in lines:
        line = raw.removesuffix("\r") if WINDOWS else raw
        if empty_comment and line == "{":
            for raw in lines:
                if raw == ("}\r" if WINDOWS else "}"):
                    break
            else:
                raise Invalid("unterminated listing comment")
        else:
            require(not re.search(r"(?i)^\s*(?:\w+ )*(?:warnings?|errors?)\b", line),
                    "7-Zip warning or error")
            yield line
        empty_comment = line == "Comment = "


def parse_listing(data, kind):
    headers, entries = [], []
    record = None
    files = False
    for line in listing_lines(data):
        if line in ("--", "----", "----------"):
            require(not files, "unexpected archive layer")
            files = line == "----------"
            record = None
            if not files:
                record = {}
                headers.append((line, record))
        elif not line:
            if files:
                record = None
        elif not headers:
            require(" = " not in line and not files, "unexpected listing preamble")
        else:
            key, sep, value = line.partition(" = ")
            require(sep and key.strip() == key and key, "malformed listing field")
            if record is None:
                require(files and key == "Path", "expected listing path")
                record = {}
                entries.append(record)
            require(key not in record, f"duplicate listing field: {key}")
            record[key] = value
    require(files and headers and headers[0][0] == "--", "expected archive header and files")
    top = headers[0][1]
    require(top.get("Type") == kind, f"expected {kind}, got {top.get('Type')}")
    require(all(h.get("Path") for _, h in headers), "missing archive path")
    if kind == "Dmg":
        require([s for s, _ in headers] == ["--", "----", "--"]
                and "Type" not in headers[1][1] and headers[2][1].get("Type") == "HFS"
                and headers[1][1]["Path"] == headers[2][1]["Path"], "expected nested HFS in Dmg")
    else:
        require(len(headers) == 1, "unexpected archive layer")
    members = {}
    for entry in entries:
        separator = "\\" if WINDOWS else "/"
        require(("/" if WINDOWS else "\\") not in entry["Path"], "unexpected archive separator")
        path = entry["Path"].replace(separator, "/")
        hidden = kind == "Dmg" and path == "Chunker/.HFS+ Private Directory Data\r"
        require(hidden or (path.isprintable()
                           and not set(path.split("/")) & {"", ".", ".."}),
                f"unsafe archive path: {path}")
        require("Type" not in entry, f"{path}: unexpected member type field")
        members.setdefault(path.casefold(), []).append((path, entry))
    return top, members


def member_size(members, path, kind, executable, limit):
    parts = path.split("/")
    for depth in range(1, len(parts) + 1):
        name = "/".join(parts[:depth])
        matches = members.get(name.casefold(), [])
        require(len(matches) == 1 and matches[0][0] == name, f"{name}: expected one exact member")
        entry = matches[0][1]
        require(not any(value for key, value in entry.items() if "link" in key.lower())
                and entry.get("Alternate Stream", "-") == "-", f"{name}: unexpected link")
        mode = entry.get("Mode", "")
        if name != path:
            require(entry.get("Folder") == "+" and mode.startswith("d"),
                    f"{name}: expected directory")
    if kind == "Nsis":
        require(entry.get("Folder", "-") == "-" and (not mode or mode.startswith("-"))
                and "D" not in entry.get("Attributes", ""), f"{path}: expected regular file")
    else:
        require(entry.get("Folder") == "-" and re.fullmatch(r"-(?:[r-][w-][xSsTt-]){3}", mode),
                f"{path}: expected regular file")
        require(not executable or any(bit in "xst" for bit in mode[3::3]),
                f"{path}: expected executable")
    size = entry.get("Size")
    if kind == "Nsis" and size == "":
        return None
    require(size and re.fullmatch("[0-9]{1,20}", size) and 0 < int(size) <= limit,
            f"{path}: invalid size")
    return int(size)


def select(path, tools, kind, required, offset=None):
    raw = tools("7-Zip", ["l", "-slt", "-sccUTF-8", "--", path], LISTING)
    header, members = parse_listing(raw, kind)
    if kind == "SquashFS":
        require(header.get("Offset") == str(offset),
                f"expected SquashFS offset {offset}, got {header.get('Offset')}")
    if kind == "Dmg":
        for entries in members.values():
            for name, _ in entries:
                parts = name.split("/")
                require(parts[0] == "Chunker", "expected one Chunker volume")
                if len(parts) > 1 and parts[1].casefold().endswith(".app"):
                    require(parts[1] == "Chunker.app", f"expected only {BUNDLE}")
    sizes = {name: member_size(members, name, kind, executable, limit)
             for name, executable, limit in required}
    result = {}
    for name, _, limit in required:
        args = ["x", "-so", "-ssc", "-spd", "--", path, name.replace("/", os.sep)]
        try:
            data = tools("7-Zip", args, limit)
        except Invalid as exc:
            raise Invalid(f"{name}: {exc}") from exc
        size = sizes[name]
        require(size is None or len(data) == size, f"{name}: expected {size} bytes, got {len(data)}")
        require(0 < len(data) <= limit, f"{name}: expected nonempty data")
        result[name] = data
    return result


VERSION_COMMAND = (
    "$ErrorActionPreference='Stop';"
    "$i=[System.Diagnostics.FileVersionInfo]::GetVersionInfo($env:SETUP);"
    "[Console]::WriteLine($i.ProductName);[Console]::WriteLine($i.ProductVersion)"
)


def check_setup(path, version, tools):
    with path.open("rb") as stream:
        wrapper = check_pe(stream, setup=True)
    resources = tools("pwsh", ["-NoProfile", "-NonInteractive", "-Command", VERSION_COMMAND],
                      MIB, extra={"SETUP": str(path)})
    require(resources.replace(b"\r\n", b"\n") == f"Chunker\n{version}\n".encode(),
            f"expected setup ProductName=Chunker and ProductVersion={version}")
    data = select(path, tools, "Nsis", [(EXE, True, EXECUTABLE)])
    check_pe(io.BytesIO(data[EXE]))
    return f"NSIS {wrapper}, ProductVersion={version}, {EXE} x64"


def check_appimage(path, tools):
    with path.open("rb") as stream:
        offset = check_elf(stream, launcher=True)
    data = select(path, tools, "SquashFS", [
        ("AppRun", True, EXECUTABLE), (DESKTOP, False, MIB), (APP, True, EXECUTABLE)], offset)
    message = f"{DESKTOP}: expected unique Desktop Entry Name=Chunker and Exec=chunker-gui"
    active = seen = False
    values = {}
    for line in data[DESKTOP].decode("utf-8").split("\n"):
        line = line.removesuffix("\r")
        if not line or line.startswith("#"):
            continue
        if line.startswith("["):
            active = line == "[Desktop Entry]"
            require(not (active and seen), message)
            seen |= active
        elif active:
            key, sep, value = line.partition("=")
            require(sep and key.strip() == key and key not in values, message)
            values[key] = value
    require(values.get("Name") == "Chunker" and values.get("Exec") == "chunker-gui", message)
    check_elf(io.BytesIO(data[APP]))
    return f"x64 AppImage, SquashFS at {offset}, AppRun, {DESKTOP}, {APP} x64; version from filename only"


class PlistFields(dict):
    def __setitem__(self, key, value):
        require(key not in self, f"{PLIST}: duplicate {key}")
        super().__setitem__(key, value)


def check_dmg(path, version, tools):
    data = select(path, tools, "Dmg", [(PLIST, False, MIB), (MAC, True, EXECUTABLE)])
    try:
        info = plistlib.loads(data[PLIST], dict_type=PlistFields)
    except Invalid:
        raise
    except Exception as exc:
        raise Invalid(f"{PLIST}: invalid property list: {exc}") from exc
    require(isinstance(info, dict), f"{PLIST}: expected dictionary")
    for key, expected in (("CFBundleIdentifier", "com.huntr6420.chunker"),
                          ("CFBundleShortVersionString", version), ("CFBundleExecutable", "chunker-gui")):
        value = info.get(key)
        require(isinstance(value, str), f"{PLIST}: expected {key} string, got {type(value).__name__}")
        require(value == expected, f"{PLIST}: expected {key}={expected}, got {value[:128]}")
    check_macho(data[MAC])
    return f"Dmg/HFS {PLIST} {version}, {MAC} ARM64"


def check_fields(data, version):
    expected = {"Package": "chunker", "Version": version, "Architecture": "amd64"}
    names = {key.lower(): key for key in expected}
    values = {}
    current = None
    for line in data.decode("utf-8").rstrip("\n").split("\n"):
        if line.startswith((" ", "\t")):
            require(current is None, f"continued {current}")
            continue
        field, sep, value = line.partition(":")
        require(sep and re.fullmatch("[!-9;-~]+", field), "malformed Debian control paragraph")
        current = names.get(field.lower())
        if current:
            require(current not in values, f"duplicate {current}")
            values[current] = value.strip(" \t")
    for key, value in expected.items():
        require(values.get(key) == value, f"expected {key}={value}, got {values.get(key)}")


def check_tar(stream):
    # Decode one header at a time. tarfile's general iterator tolerates missing
    # end blocks and may allocate extended metadata before returning a member.
    error = "incomplete or malformed Debian tar"
    length = stream.seek(0, os.SEEK_END)
    require(length <= TAR and length % 512 == 0, error)
    stream.seek(0)
    app = None
    count = 0
    while True:
        block = stream.read(512)
        if block == bytes(512):
            require(stream.read(512) == bytes(512), error)
            while tail := stream.read(65536):
                require(not any(tail), error)
            break
        count += 1
        require(count <= 65536, "too many Debian tar members")
        try:
            item = tarfile.TarInfo.frombuf(block, "utf-8", "strict")
        except tarfile.HeaderError as exc:
            raise Invalid(error) from exc
        # No extended names, sparse layouts or pax overrides in this package.
        require(item.type in (b"0", b"\0", b"1", b"2", b"5"),
                f"{item.name}: unsupported tar member type")
        require(item.isreg() or item.size == 0, f"{item.name}: expected zero size for directory or link")
        after = stream.tell() + ((item.size + 511) // 512) * 512
        require(item.size >= 0 and after <= length, error)
        name = item.name.removeprefix("./")
        if name == "." and item.isdir():
            name = ""
        else:
            require(name.isprintable() and "\\" not in name and not
                    set(name.split("/")) & {"", ".", ".."}, f"unsafe tar path: {item.name}")
        if name in ("usr", "usr/bin"):
            require(item.isdir(), f"{name}: expected directory")
        if name == APP:
            require(app is None, f"{APP}: duplicate tar member")
            require(item.isreg() and item.mode & 0o111, f"{APP}: expected regular executable")
            require(0 < item.size <= EXECUTABLE, f"{APP}: invalid size")
            app = stream.read(item.size)
            require(len(app) == item.size, error)
        stream.seek(after)
    require(app is not None, f"{APP}: missing tar member")
    check_elf(io.BytesIO(app))


def check_deb(path, version, tools):
    fields = tools("dpkg-deb", ["--field", path], MIB)
    check_fields(fields, version)
    with (path.parent / "data.tar").open("x+b") as spool:
        tools("dpkg-deb", ["--fsys-tarfile", path], TAR, spool=spool)
        check_tar(spool)
    return f"chunker {version} amd64, {APP} x64"


def inspect_package(kind, path, version, tools):
    if kind == "nsis":
        return check_setup(path, version, tools)
    if kind == "deb":
        with path.open("rb") as stream:
            require(stream.read(8) == b"!<arch>\n", "expected Debian ar archive")
        return check_deb(path, version, tools)
    if kind == "appimage":
        return check_appimage(path, tools)
    if kind == "dmg":
        return check_dmg(path, version, tools)
    raise Invalid(f"unsupported package: {kind}")


# The order of formats is also the order of inspection and of both records.
TARGETS = {
    "x86_64-pc-windows-msvc": ("Windows", "windows", "x64", {"nsis": "x64-setup.exe"}),
    "x86_64-unknown-linux-gnu": ("Linux", "ubuntu", "x64",
                                 {"deb": "amd64.deb", "appimage": "amd64.AppImage"}),
    "aarch64-apple-darwin": ("macOS", "macos", "arm64", {"dmg": "aarch64.dmg"}),
}
SMOKE = {
    "Windows": "Pending owner Windows smoke test (NSIS + WebView2 check).",
    "Linux": "Pending owner smoke test on Ubuntu (.deb) and CachyOS (.AppImage with literal trailing-space path check).",
    "macOS": "Pending owner smoke test on macOS (.dmg launch and Cmd+Q from idle and active operation).",
}


def expect(env, key, value):
    require(env.get(key) == value, f"expected {key}={value}, got {env.get(key)}")


def architecture(env):
    require(not env.get("CARGO_BUILD_TARGET"), "expected unset CARGO_BUILD_TARGET")
    target = env.get("RUST_TARGET")
    require(target in TARGETS, f"unsupported Rust target: {target}")
    system, platform, arch, _ = TARGETS[target]
    expect(env, "RUNNER_OS", system)
    expect(env, "RUNNER_LABEL", platform + "-latest")
    expect(env, "PLATFORM_NAME", platform)
    return arch


def metadata(env):
    expect(env, "RUST_ARCH", architecture(env))
    version = env.get("APP_VERSION", "")
    require(re.fullmatch(r"(?:0|[1-9][0-9]*)(?:\.(?:0|[1-9][0-9]*)){2}", version),
            f"expected stable ASCII APP_VERSION, got {version}")
    full, short = env.get("FULL_SHA", ""), env.get("SHORT_SHA", "")
    require(re.fullmatch("[a-f0-9]{40}", full), "expected 40 lowercase hex digits for FULL_SHA")
    require(7 <= len(short) <= 40 and full.startswith(short),
            f"expected matching 7-40 digit SHORT_SHA, got {short}")
    require(re.fullmatch(r"rustc 1\.100\.1(?: [ -~]+)?", env.get("RUSTC_VERSION", "")),
            "expected RUSTC_VERSION rustc 1.100.1")
    require(env.get("TAURI_CLI_VERSION") == "tauri-cli 2.13.0",
            "expected TAURI_CLI_VERSION tauri-cli 2.13.0")
    return TARGETS[env["RUST_TARGET"]][3]


def plain(path):
    info = path.lstat()
    require(not stat.S_ISLNK(info.st_mode) and not
            getattr(info, "st_file_attributes", 0) & stat.FILE_ATTRIBUTE_REPARSE_POINT,
            f"link or reparse point: {path}")
    return info


def directory(path):
    require(path.is_absolute() and ".." not in path.parts, f"expected absolute directory: {path}")
    try:
        require(stat.S_ISDIR(plain(path).st_mode), f"expected directory: {path}")
    except FileNotFoundError:
        raise Invalid(f"missing directory: {path}") from None
    return path


def absent(path):
    try:
        path.lstat()
    except FileNotFoundError:
        return
    raise Invalid("artifact-stage: expected absent destination")


def inventory(build, formats, version):
    bundle = directory(directory(build / "release") / "bundle")
    files = {}
    for kind, suffix in formats.items():
        name = f"Chunker_{version}_{suffix}"
        for path in directory(bundle / kind).iterdir():
            info = plain(path)
            helper = kind == "dmg" and (path.name == "bundle_dmg.sh" or path.name.endswith(".icns"))
            if stat.S_ISDIR(info.st_mode) and path.name != name and not helper:
                continue
            require(stat.S_ISREG(info.st_mode), f"{path.name}: expected regular file")
            if helper:
                continue
            require(path.name == name and kind not in files,
                    f"{kind}: expected only {name}, got {path.name}")
            require(info.st_size > 0, f"{name}: expected nonempty file")
            files[kind] = path
        require(kind in files, f"{kind}: missing {name}")
    return files


def transfer(path, destination=None):
    info = plain(path)
    require(stat.S_ISREG(info.st_mode), f"{path.name}: expected regular file")
    digest = hashlib.sha256()
    length = 0
    with path.open("rb") as source:
        while data := source.read(MIB):
            length += len(data)
            require(length <= info.st_size, f"{path.name}: file grew")
            digest.update(data)
            if destination is not None:
                require(destination.write(data) == len(data), f"{path.name}: short write")
    require(length == info.st_size and length > 0, f"{path.name}: incomplete file")
    return length, digest.hexdigest()


def records(env, verified):
    newline = "\r\n" if env["RUNNER_OS"] == "Windows" else "\n"
    lines = [
        "Status: Built for owner smoke testing only; unsigned and unnotarized for release.",
        "Install and launch checks: " + SMOKE[env["RUNNER_OS"]],
        "Commit SHA: " + env["FULL_SHA"],
        "Runner label: " + env["RUNNER_LABEL"],
        "Rust target triple: " + env["RUST_TARGET"],
        "Rust version: " + env["RUSTC_VERSION"],
        "Tauri CLI version: " + env["TAURI_CLI_VERSION"],
        "Configured app version: " + env["APP_VERSION"],
        "Validated installers:",
    ]
    sums = []
    for name, (length, digest) in verified.items():
        sums.append(f"{digest}  {name}")
        lines.append(f"  - {name} ({length} bytes, sha256={digest})")
    return {"SHA256SUMS": (newline.join(sums) + newline).encode(),
            "BUILD_RECORD.txt": (newline.join(lines) + newline).encode()}


def write_records(candidate, data):
    for name, content in data.items():
        with (candidate / name).open("xb") as out:
            require(out.write(content) == len(content), f"{name}: short write")


def stage(env):
    formats = metadata(env)
    temp = directory(Path(env.get("RUNNER_TEMP", "")))
    build = directory(Path(env.get("CARGO_TARGET_DIR", "")))
    final = temp / "artifact-stage"
    absent(final)
    files = inventory(build, formats, env["APP_VERSION"])
    private = Path(tempfile.mkdtemp(dir=temp, prefix="inspection-"))
    verified = {}
    for path in files.values():
        with (private / path.name).open("xb") as output:
            verified[path.name] = transfer(path, output)
    tools = Tools(private)
    for kind, path in files.items():
        try:
            detail = inspect_package(kind, private / path.name, env["APP_VERSION"], tools)
        except Exception as exc:
            raise Invalid(f"{path.name}: {exc}") from exc
        print(f"Inspected {safe(path.name)}: {safe(detail)}", flush=True)
    for name, fingerprint in verified.items():
        require(transfer(private / name) == fingerprint, f"{name}: inspected bytes changed")
    candidate = Path(tempfile.mkdtemp(dir=temp, prefix="package-"))
    for name in verified:
        (private / name).rename(candidate / name)
    data = records(env, verified)
    try:
        write_records(candidate, data)
    except OSError as exc:
        raise Invalid(f"writing package records: {exc}") from exc
    expected = verified | {n: (len(b), hashlib.sha256(b).hexdigest()) for n, b in data.items()}
    require({p.name for p in candidate.iterdir()} == expected.keys(), "unexpected staged file set")
    for name, fingerprint in expected.items():
        require(transfer(candidate / name) == fingerprint, f"{name}: staged bytes changed")
    for name, (length, digest) in verified.items():
        print(f"Validated installer: {name} ({length} bytes) sha256={digest}", flush=True)
    # One writer in the private runner directory. A portable rename cannot
    # exclude a hostile concurrent replacement between this check and rename.
    absent(final)
    candidate.rename(final)


def main():
    try:
        system = {"win32": "Windows", "linux": "Linux", "darwin": "macOS"}.get(sys.platform)
        require(system, f"unsupported host: {sys.platform}")
        expect(os.environ, "RUNNER_OS", system)
        if sys.argv[1:] == ["--arch"]:
            sys.stdout.write(architecture(os.environ))
        else:
            require(len(sys.argv) == 1, "expected no arguments or --arch")
            stage(os.environ)
        return 0
    except Exception as exc:
        label = safe(os.environ.get("PLATFORM_NAME", "unknown"))[:64]
        print(f"{label}: package validation failed: {safe(exc)}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
