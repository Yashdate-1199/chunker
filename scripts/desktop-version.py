"""Print the agreed desktop release version for the Package workflow."""

import json
import re
import sys
import tomllib


CARGO = "gui/src-tauri/Cargo.toml"
TAURI = "gui/src-tauri/tauri.conf.json"
CORE = "core/Cargo.toml"
CLI = "cli/Cargo.toml"
ROOT_LOCK = "Cargo.lock"
FUZZ_LOCK = "fuzz/Cargo.lock"
RELEASE = re.compile(r"(?:0|[1-9][0-9]*)(?:\.(?:0|[1-9][0-9]*)){2}")


def validate(path, value):
    if not isinstance(value, str) or not RELEASE.fullmatch(value):
        sys.exit(f"{path}: expected a stable major.minor.patch version")
    return value


def read_toml(path):
    try:
        with open(path, "rb") as file:
            return tomllib.load(file)
    except OSError:
        sys.exit(f"{path}: cannot read file")
    except (ValueError, RecursionError):
        sys.exit(f"{path}: invalid TOML")


def cargo_package(path):
    package = read_toml(path).get("package")
    if not isinstance(package, dict):
        sys.exit(f"{path}: expected a [package] table")
    if "version" not in package:
        sys.exit(f"{path}: missing [package].version")
    validate(f"{path}: [package].version", package["version"])
    return package


def check_name(path, package, name):
    if package.get("name") != name:
        sys.exit(f"{path}: expected [package].name = {name}")


def lock_packages(path):
    packages = read_toml(path).get("package")
    if not isinstance(packages, list) or not all(isinstance(p, dict) for p in packages):
        sys.exit(f"{path}: expected an array of package tables")
    return packages


def check_locked(path, packages, manifest, package):
    name = package["name"]
    matches = [p for p in packages if p.get("name") == name]
    if len(matches) != 1:
        sys.exit(f"{path}: expected one {name} entry, found {len(matches)}")
    locked = matches[0]
    if "source" in locked:
        sys.exit(f"{path}: {name}: unexpected source")
    if "version" not in locked:
        sys.exit(f"{path}: {name}: missing version")
    version = validate(f"{path}: {name}: version", locked["version"])
    if version != package["version"]:
        sys.exit(
            f"{name} version mismatch: {manifest} = {package['version']}, {path} = {version}"
        )


def reject_json_constant(token):
    sys.exit(f"{TAURI}: invalid JSON constant: {token}")


def tauri_version():
    try:
        with open(TAURI, encoding="utf-8") as file:
            # Tuples preserve duplicate object keys and distinguish objects from arrays.
            config = json.load(file, object_pairs_hook=tuple, parse_constant=reject_json_constant)
    except OSError:
        sys.exit(f"{TAURI}: cannot read file")
    except (ValueError, RecursionError):
        sys.exit(f"{TAURI}: invalid JSON")

    if not isinstance(config, tuple):
        sys.exit(f"{TAURI}: expected a top-level object")
    versions = [value for key, value in config if key == "version"]
    if len(versions) != 1:
        sys.exit(f"{TAURI}: expected exactly one top-level version")
    return validate(f"{TAURI}: version", versions[0])


if __name__ == "__main__":
    gui = cargo_package(CARGO)
    cargo = gui["version"]
    tauri = tauri_version()
    if cargo != tauri:
        sys.exit(f"Desktop version mismatch: {CARGO} = {cargo}, {TAURI} = {tauri}")
    check_name(CARGO, gui, "chunker-gui")
    core = cargo_package(CORE)
    check_name(CORE, core, "chunker-core")
    cli = cargo_package(CLI)
    check_name(CLI, cli, "cli")

    root = lock_packages(ROOT_LOCK)
    check_locked(ROOT_LOCK, root, CORE, core)
    check_locked(ROOT_LOCK, root, CLI, cli)
    check_locked(ROOT_LOCK, root, CARGO, gui)
    check_locked(FUZZ_LOCK, lock_packages(FUZZ_LOCK), CORE, core)

    # Avoid a CR from Windows line endings in Bash command substitution.
    sys.stdout.write(cargo)
