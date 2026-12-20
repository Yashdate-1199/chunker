"""Run with python scripts/test-desktop-version.py from the repository root."""

from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory
import tomllib
import unittest


VALIDATOR = Path(__file__).with_name("desktop-version.py").resolve()
CARGO = "gui/src-tauri/Cargo.toml"
TAURI = "gui/src-tauri/tauri.conf.json"
CORE = "core/Cargo.toml"
CLI = "cli/Cargo.toml"
ROOT = "Cargo.lock"
FUZZ = "fuzz/Cargo.lock"
PACKAGES = {
    "chunker-core": (CORE, "0.2.0"),
    "cli": (CLI, "0.1.1"),
    "chunker-gui": (CARGO, "0.2.1"),
}
LOCKS = [(ROOT, name) for name in PACKAGES] + [(FUZZ, "chunker-core")]
INVALID = ("0.02.1", "0.2", "0.2.1-rc", "0.2.１")
STABLE = "expected a stable major.minor.patch version"
MISMATCH = f"Desktop version mismatch: {CARGO} = 0.2.1, {TAURI} = 0.2.0"


def entry(name, version):
    return f'[[package]]\nname = "{name}"\nversion = "{version}"\n'


def fixture(core="0.2.0", cli="0.1.1", desktop="0.2.1"):
    return {
        CORE: f'[package]\nname = "chunker-core"\nversion = "{core}"\n',
        CLI: f'[package]\nname = "cli"\nversion = "{cli}"\n',
        CARGO: f'[package]\nname = "chunker-gui"\nversion = "{desktop}"\n',
        TAURI: f'{{"version":"{desktop}"}}',
        ROOT: entry("chunker-gui", desktop) + entry("cli", cli) + entry("chunker-core", core),
        FUZZ: entry("chunker-fuzz", "0.0.0") + entry("chunker-core", core),
    }


def validate(root):
    return subprocess.run(
        [sys.executable, VALIDATOR], cwd=root, capture_output=True, timeout=10
    )


class DesktopVersion(unittest.TestCase):
    def assert_success(self, result, expected):
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stderr, b"")
        self.assertEqual(result.stdout, expected)

    def check(self, files, *, expected=b"0.2.1", error=None):
        with TemporaryDirectory() as tmp:
            root = Path(tmp)
            for path, text in files.items():
                file = root / path
                file.parent.mkdir(parents=True, exist_ok=True)
                file.write_text(text, encoding="utf-8")
            result = validate(root)
        if error is None:
            self.assert_success(result, expected)
        else:
            self.assertEqual(result.returncode, 1, result)
            self.assertEqual(result.stdout, b"")
            self.assertNotIn(b"Traceback", result.stderr)
            self.assertEqual(result.stderr.decode().splitlines(), [error])

    def reject(self, path, text, error):
        files = fixture()
        files[path] = text
        self.check(files, error=error)

    def test_real_checkout(self):
        root = VALIDATOR.parent.parent
        with (root / CARGO).open("rb") as file:
            expected = tomllib.load(file)["package"]["version"].encode("ascii")
        self.assert_success(validate(root), expected)

    def test_current_release(self):
        self.check(fixture("0.1.0", "0.1.0", "0.2.0"), expected=b"0.2.0")

    def test_coordinated_release(self):
        self.check(fixture())

    def test_future_release(self):
        self.check(fixture("1.20.3", "2.0.41", "3.4.5"), expected=b"3.4.5")

    def test_matching_release_ignores_other_scopes(self):
        files = fixture()
        for path in (CARGO, CORE, CLI):
            files[path] += '[package.metadata]\nversion = "9.9.9"\n'
        files[TAURI] = '{"nested":{"version":"9.9.9","version":1},"version":"0.2.1"}'
        for lock in (ROOT, FUZZ):
            files[lock] = entry("other", "2.0.0") + files[lock] + entry("other", "1.0.0")
        self.check(files)

    def test_repeated_unrelated_key(self):
        self.check({**fixture(), TAURI: '{"x":1,"version":"0.2.1","x":2}'})

    def test_mismatch_reports_both_inputs(self):
        self.reject(TAURI, '{"version":"0.2.0"}', MISMATCH)

    def test_rejects_nonstandard_json_constants_in_nested_fields(self):
        for token in ("NaN", "Infinity", "-Infinity"):
            with self.subTest(token=token):
                self.reject(
                    TAURI, '{"version":"0.2.1","nested":{"value":' + token + '}}',
                    f"{TAURI}: invalid JSON constant: {token}",
                )

    def test_missing_or_duplicate_version(self):
        cargo = fixture()[CARGO]
        for extra in ("[package]", 'version = "0.2.1"'):
            with self.subTest(extra=extra):
                self.reject(CARGO, cargo + extra, f"{CARGO}: invalid TOML")
        for tauri in (
            '{"nested":{"version":"0.2.1"}}',
            '{"version":"0.2.1","version":"0.2.1"}',
            '{"version":"0.2.0","version":"0.2.1"}',
        ):
            with self.subTest(tauri=tauri):
                self.reject(TAURI, tauri, f"{TAURI}: expected exactly one top-level version")
        self.reject(TAURI, "[]", f"{TAURI}: expected a top-level object")

    def test_matching_invalid_versions(self):
        # Even if Tauri agrees, an invalid desktop Cargo version wins first.
        for version in INVALID:
            with self.subTest(version=version):
                files = fixture()
                for path in (CARGO, TAURI):
                    files[path] = files[path].replace("0.2.1", version)
                self.check(files, error=f"{CARGO}: [package].version: {STABLE}")

    def test_invalid_version_fields(self):
        for path in (CARGO, CORE, CLI, TAURI):
            for value in ("42", *(f'"{v}"' for v in INVALID)):
                with self.subTest(path=path, value=value):
                    if path == TAURI:
                        text = f'{{"version":{value}}}'
                        field = "version"
                    else:
                        text = fixture()[path].split("version =")[0] + f"version = {value}"
                        field = "[package].version"
                    self.reject(path, text, f"{path}: {field}: {STABLE}")

    def test_missing_and_malformed_files(self):
        for path in fixture():
            with self.subTest(path=path, fault="missing"):
                files = fixture()
                del files[path]
                self.check(files, error=f"{path}: cannot read file")
            with self.subTest(path=path, fault="syntax"):
                kind = "JSON" if path == TAURI else "TOML"
                self.reject(path, "[", f"{path}: invalid {kind}")

    def test_manifest_structure_and_identity(self):
        for name, (path, version) in PACKAGES.items():
            for value in ("", 'package = "bad"', "[[package]]"):
                with self.subTest(path=path, value=value):
                    self.reject(path, value, f"{path}: expected a [package] table")
            with self.subTest(path=path, fault="nested only"):
                text = f'[package]\nname = "{name}"\n[package.metadata]\nversion = "{version}"'
                self.reject(path, text, f"{path}: missing [package].version")
            for field in ("", 'name = "wrong"', "name = 42"):
                with self.subTest(path=path, field=field):
                    text = f'[package]\n{field}\nversion = "{version}"'
                    self.reject(path, text, f"{path}: expected [package].name = {name}")

    def stale(self, lock, name):
        path, version = PACKAGES[name]
        text = fixture()[lock].replace(entry(name, version), entry(name, "9.8.7"))
        self.reject(lock, text, f"{name} version mismatch: {path} = {version}, {lock} = 9.8.7")

    def test_stale_root_core(self):
        self.stale(ROOT, "chunker-core")

    def test_stale_root_cli(self):
        self.stale(ROOT, "cli")

    def test_stale_root_gui(self):
        self.stale(ROOT, "chunker-gui")

    def test_stale_fuzz_core(self):
        self.stale(FUZZ, "chunker-core")

    def test_lock_structure(self):
        for lock in (ROOT, FUZZ):
            for text in ("", "[package]", "package = 42", "package = [42]"):
                with self.subTest(lock=lock, text=text):
                    self.reject(lock, text, f"{lock}: expected an array of package tables")

    def test_lock_entry_count(self):
        for lock, name in LOCKS:
            local = entry(name, PACKAGES[name][1])
            external = local + 'source = "registry+https://example.org"\n'
            for replacement, count in (
                ("", 0), (local + local, 2), (local + entry(name, "8.8.8"), 2),
                (local + external, 2), (external + local, 2),
            ):
                with self.subTest(lock=lock, name=name, replacement=replacement):
                    text = fixture()[lock].replace(local, replacement)
                    self.reject(lock, text, f"{lock}: expected one {name} entry, found {count}")

    def test_lock_entry_fields(self):
        for lock, name in LOCKS:
            local = entry(name, PACKAGES[name][1])
            fields = [
                (local + 'source = "registry+https://example.org"', "unexpected source"),
                (local + 'source = ""', "unexpected source"),
                (local.split("version =")[0], "missing version"),
                (local.split("version =")[0] + "version = 42", f"version: {STABLE}"),
            ]
            for version in INVALID:
                fields.append((entry(name, version), f"version: {STABLE}"))
            for replacement, cause in fields:
                with self.subTest(lock=lock, name=name, replacement=replacement):
                    text = fixture()[lock].replace(local, replacement + "\n")
                    self.reject(lock, text, f"{lock}: {name}: {cause}")

    def test_failure_precedence(self):
        files = fixture()
        files[FUZZ] = "["
        entries = ""
        for name in ("chunker-core", "cli", "chunker-gui"):
            files[ROOT] = entries or "package = []"
            self.check(files, error=f"{ROOT}: expected one {name} entry, found 0")
            entries += entry(name, PACKAGES[name][1])
        files[ROOT] = "["
        for name in ("cli", "chunker-core", "chunker-gui"):
            path, _ = PACKAGES[name]
            files[path] = files[path].replace(name, "wrong")
            self.check(files, error=f"{path}: expected [package].name = {name}")
        files[TAURI] = '{"version":"0.2.0"}'
        self.check(files, error=MISMATCH)


if __name__ == "__main__":
    unittest.main()
