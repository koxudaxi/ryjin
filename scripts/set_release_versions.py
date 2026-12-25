"""Write a release version into ryjin manifests, lockfiles, package metadata, and CHANGELOG.md.

Updated files:
- `crates/ryjin/Cargo.toml`
- `pyproject.toml`
- `Cargo.lock`
- `python/ryjin/__init__.py`
- `CHANGELOG.md` (when `--changelog YYYY-MM-DD` is provided)

Vendored `heki_*` crates keep their workspace version (`0.38.0`).

Usage:
    python3 scripts/set_release_versions.py 0.1.0
    python3 scripts/set_release_versions.py 0.1.0 --changelog 2026-12-26
"""

from __future__ import annotations

import argparse
import re
import sys
import tomllib
from pathlib import Path
from typing import NoReturn

ROOT = Path(__file__).resolve().parent.parent
RELEASE_VERSION = re.compile(
    r"(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(-(alpha|beta|rc)\.(0|[1-9][0-9]*))?"
)
ISO_DATE = re.compile(r"[0-9]{4}-[0-9]{2}-[0-9]{2}")
PYTHON_VERSION_RE = re.compile(r'^(__version__\s*=\s*")([^"]+)(")', re.MULTILINE)
CARGO_LOCK_RYJIN_RE = re.compile(
    r'(\[\[package\]\]\nname = "ryjin"\nversion = ")([^"]+)(")', re.MULTILINE
)


def fail(msg: str) -> NoReturn:
    sys.exit(f"cannot set release version: {msg}")


def manifest_versions(root: Path) -> dict[str, str]:
    """Return the ryjin version declared by each release manifest."""
    cargo_p = root / "crates" / "ryjin" / "Cargo.toml"
    pyproj_p = root / "pyproject.toml"
    lock_p = root / "Cargo.lock"
    init_p = root / "python" / "ryjin" / "__init__.py"

    versions: dict[str, str] = {}
    versions["crates/ryjin/Cargo.toml"] = tomllib.loads(cargo_p.read_text(encoding="utf-8"))[
        "package"
    ]["version"]
    versions["pyproject.toml"] = tomllib.loads(pyproj_p.read_text(encoding="utf-8"))["project"][
        "version"
    ]

    lock_match = CARGO_LOCK_RYJIN_RE.search(lock_p.read_text(encoding="utf-8"))
    if lock_match is None:
        fail("Cargo.lock: package `ryjin` entry not found")
    versions["Cargo.lock"] = lock_match.group(2)

    if not init_p.is_file():
        fail("python/ryjin/__init__.py not found")
    py_match = PYTHON_VERSION_RE.search(init_p.read_text(encoding="utf-8"))
    if py_match is None:
        fail("python/ryjin/__init__.py: `__version__` assignment not found")
    versions["python/ryjin/__init__.py"] = py_match.group(2)
    return versions


def update_ryjin_crate_toml(text: str, version: str) -> str:
    text, n_pkg = re.subn(
        r'(name\s*=\s*"ryjin"\s+version\s*=\s*")[^"]+(")',
        rf"\g<1>{version}\2",
        text,
        count=1,
    )
    if n_pkg != 1:
        fail("crates/ryjin/Cargo.toml: could not update [package] version")
    return text


def update_pyproject_toml(text: str, version: str) -> str:
    text, n = re.subn(
        r'(\[project\]\s+name\s*=\s*"ryjin"\s+version\s*=\s*")[^"]+(")',
        rf"\g<1>{version}\2",
        text,
        count=1,
    )
    if n != 1:
        fail("pyproject.toml: could not update [project] version")
    return text


def update_cargo_lock(text: str, version: str) -> str:
    text, n = CARGO_LOCK_RYJIN_RE.subn(rf"\g<1>{version}\2", text, count=1)
    if n != 1:
        fail("Cargo.lock: package `ryjin` entry not found")
    return text


def update_python_init(text: str, version: str) -> str:
    text, n = PYTHON_VERSION_RE.subn(rf"\g<1>{version}\3", text, count=1)
    if n != 1:
        fail("python/ryjin/__init__.py: could not update `__version__`")
    return text


def update_changelog(text: str, version: str, date: str) -> str:
    heading = f"## [{version}] - Unreleased"
    dated = f"## [{version}] - {date}"
    if dated in text:
        return text
    if heading not in text:
        fail(f"CHANGELOG.md: `{heading}` heading not found")
    return text.replace(heading, dated, 1)


def apply_version(root: Path, version: str, changelog_date: str | None) -> None:
    if not RELEASE_VERSION.fullmatch(version):
        fail(f"{version!r} is not a valid SemVer/PEP 440 release version")
    if changelog_date is not None and not ISO_DATE.fullmatch(changelog_date):
        fail(f"{changelog_date!r} is not YYYY-MM-DD")

    cargo_p = root / "crates" / "ryjin" / "Cargo.toml"
    pyproj_p = root / "pyproject.toml"
    lock_p = root / "Cargo.lock"
    init_p = root / "python" / "ryjin" / "__init__.py"
    chg_p = root / "CHANGELOG.md"

    new_cargo = update_ryjin_crate_toml(cargo_p.read_text(encoding="utf-8"), version)
    new_pyproj = update_pyproject_toml(pyproj_p.read_text(encoding="utf-8"), version)
    new_lock = update_cargo_lock(lock_p.read_text(encoding="utf-8"), version)
    new_init = update_python_init(init_p.read_text(encoding="utf-8"), version)
    new_chg = (
        update_changelog(chg_p.read_text(encoding="utf-8"), version, changelog_date)
        if changelog_date
        else None
    )

    assert tomllib.loads(new_cargo)["package"]["version"] == version
    assert tomllib.loads(new_pyproj)["project"]["version"] == version

    cargo_p.write_text(new_cargo, encoding="utf-8", newline="\n")
    pyproj_p.write_text(new_pyproj, encoding="utf-8", newline="\n")
    lock_p.write_text(new_lock, encoding="utf-8", newline="\n")
    init_p.write_text(new_init, encoding="utf-8", newline="\n")
    if new_chg is not None:
        chg_p.write_text(new_chg, encoding="utf-8", newline="\n")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("version", help="Release version without leading `v` (e.g. 0.1.0)")
    parser.add_argument("--changelog", help="UTC publish date YYYY-MM-DD for CHANGELOG.md")
    parser.add_argument("--root", type=Path, default=ROOT, help="Workspace root directory")
    args = parser.parse_args(argv)
    apply_version(args.root.resolve(), args.version, args.changelog)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
