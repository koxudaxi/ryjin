"""Write a release version into ryjin manifests, lockfiles, package metadata, and CHANGELOG.md.

Updated files:
- `Cargo.toml` (`[workspace.package] version`)
- `crates/ryjin/Cargo.toml`
- `pyproject.toml`
- `Cargo.lock`
- `uv.lock` (when present)
- `python/ryjin/__init__.py`
- `CHANGELOG.md` (when `--changelog YYYY-MM-DD` is provided)

External `heki_*` crates are pinned by git tag in root `Cargo.toml`.

Usage:
    python3 scripts/set_release_versions.py 0.1.0
    python3 scripts/set_release_versions.py 0.1.0 --changelog 2026-12-26
"""

from __future__ import annotations

import argparse
import datetime
import re
import sys
import tomllib
from pathlib import Path
from typing import NoReturn

ROOT = Path(__file__).resolve().parent.parent

RELEASE_VERSION = re.compile(
    r"(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(-(alpha|beta|rc)\.(0|[1-9][0-9]*))?"
)
PRE_RELEASES = ("alpha", "beta", "rc")
ISO_DATE = re.compile(r"[0-9]{4}-[0-9]{2}-[0-9]{2}")

TOML_TABLE_HEADER = re.compile(r"^\[", re.MULTILINE)
VERSION_LINE = re.compile(r'^version = "(?P<value>[^"]*)"$', re.MULTILINE)
PYTHON_VERSION_RE = re.compile(r'^(__version__\s*=\s*")(?P<value>[^"]+)(")', re.MULTILINE)
CARGO_LOCK_RYJIN_RE = re.compile(
    r'^\[\[package\]\]\nname = "ryjin"\nversion = "(?P<value>[^"]*)"\n(?!source = )',
    re.MULTILINE,
)
UV_LOCK_RYJIN_RE = re.compile(
    r'^\[\[package\]\]\nname = "ryjin"\nversion = "(?P<value>[^"]*)"\nsource = \{ virtual = "\." \}$',
    re.MULTILINE,
)

UNRELEASED_HEADING = re.compile(r"^## \[(?P<version>[^\]]+)\] - Unreleased$", re.MULTILINE)
RELEASED_HEADING = re.compile(
    r"^## \[(?P<version>[^\]]+)\] - [0-9]{4}-[0-9]{2}-[0-9]{2}$", re.MULTILINE
)
UNRELEASED_SECTION = re.compile(r"^## \[Unreleased\]", re.MULTILINE | re.IGNORECASE)
LINK_DEFINITION = re.compile(r"^\[(?P<label>[^\]]+)\]: (?P<url>\S+)$", re.MULTILINE)

PINNED_DOCS = (
    "README.md",
    "docs/index.md",
    "docs/installation.md",
    "docs/getting-started.md",
    "docs/coding-agents.md",
)
PRECOMMIT_REV = re.compile(
    r"(^ *- repo: https://github\.com/koxudaxi/ryjin-pre-commit\n +rev: v)(?P<value>\S+)$",
    re.MULTILINE,
)
ACTION_REF = re.compile(r"(uses: koxudaxi/ryjin@v)(?P<value>[^\s'\"`]+)")

WORKSPACE_VERSION = "crates/ryjin/Cargo.toml"


def fail(msg: str) -> NoReturn:
    sys.exit(f"cannot set release version: {msg}")


def version_order(version: str, where: str) -> tuple[int, ...]:
    """Return a sort key matching Cargo (SemVer) and PyPI (PEP 440) release ordering."""
    match = RELEASE_VERSION.fullmatch(version)
    if match is None:
        fail(f"{where}: {version!r} is not a valid SemVer/PEP 440 release version")
    major, minor, patch, _, kind, number = match.groups()
    pre = (PRE_RELEASES.index(kind), int(number)) if kind else (len(PRE_RELEASES), 0)
    return int(major), int(minor), int(patch), *pre


def manifest_versions(root: Path = ROOT) -> dict[str, str]:
    """Return the ryjin version declared by each release manifest."""
    ws_cargo_p = root / "Cargo.toml"
    cargo_p = root / "crates" / "ryjin" / "Cargo.toml"
    pyproj_p = root / "pyproject.toml"
    lock_p = root / "Cargo.lock"
    init_p = root / "python" / "ryjin" / "__init__.py"

    versions: dict[str, str] = {}
    if ws_cargo_p.is_file():
        ws_ver = tomllib.loads(ws_cargo_p.read_text(encoding="utf-8")).get("workspace", {}).get(
            "package", {}
        ).get("version")
        if isinstance(ws_ver, str):
            versions["Cargo.toml"] = ws_ver
    versions["crates/ryjin/Cargo.toml"] = tomllib.loads(cargo_p.read_text(encoding="utf-8"))[
        "package"
    ]["version"]
    versions["pyproject.toml"] = tomllib.loads(pyproj_p.read_text(encoding="utf-8"))["project"][
        "version"
    ]

    lock_match = CARGO_LOCK_RYJIN_RE.search(lock_p.read_text(encoding="utf-8"))
    if lock_match is None:
        fail("Cargo.lock: package `ryjin` entry not found")
    versions["Cargo.lock"] = lock_match.group("value")

    uv_lock_p = root / "uv.lock"
    if uv_lock_p.is_file():
        uv_match = UV_LOCK_RYJIN_RE.search(uv_lock_p.read_text(encoding="utf-8"))
        if uv_match is None:
            fail("uv.lock: package `ryjin` entry not found")
        versions["uv.lock"] = uv_match.group("value")

    if not init_p.is_file():
        fail("python/ryjin/__init__.py not found")
    py_match = PYTHON_VERSION_RE.search(init_p.read_text(encoding="utf-8"))
    if py_match is None:
        fail("python/ryjin/__init__.py: `__version__` assignment not found")
    versions["python/ryjin/__init__.py"] = py_match.group("value")
    return versions


def table_span(text: str, header: str, file: str) -> tuple[int, int]:
    headers = list(re.finditer(rf"^\[{re.escape(header)}\]$", text, re.MULTILINE))
    if len(headers) != 1:
        fail(f"{file}: expected one `[{header}]` table, found {len(headers)}")
    start = headers[0].end()
    following = TOML_TABLE_HEADER.search(text, start)
    return start, following.start() if following else len(text)


def replace_value(
    text: str, pattern: re.Pattern[str], value: str, where: str, span: tuple[int, int] | None = None
) -> str:
    start, end = span or (0, len(text))
    matches = list(pattern.finditer(text, start, end))
    if len(matches) != 1:
        fail(f"{where}: expected one match for `{pattern.pattern}`, found {len(matches)}")
    match = matches[0]
    return text[: match.start("value")] + value + text[match.end("value") :]


def update_workspace_cargo_toml(text: str, version: str) -> str:
    span = table_span(text, "workspace.package", "Cargo.toml")
    return replace_value(text, VERSION_LINE, version, "Cargo.toml `[workspace.package]`", span)


def update_ryjin_crate_toml(text: str, version: str) -> str:
    span = table_span(text, "package", "crates/ryjin/Cargo.toml")
    return replace_value(text, VERSION_LINE, version, "crates/ryjin/Cargo.toml `[package]`", span)


def update_pyproject_toml(text: str, version: str) -> str:
    span = table_span(text, "project", "pyproject.toml")
    return replace_value(text, VERSION_LINE, version, "pyproject.toml `[project]`", span)


def update_cargo_lock(text: str, version: str) -> str:
    return replace_value(text, CARGO_LOCK_RYJIN_RE, version, "Cargo.lock `ryjin`")


def update_uv_lock(text: str, version: str) -> str:
    return replace_value(text, UV_LOCK_RYJIN_RE, version, "uv.lock `ryjin`")


def update_python_init(text: str, version: str) -> str:
    return replace_value(
        text, PYTHON_VERSION_RE, version, "python/ryjin/__init__.py `__version__`"
    )


def link_definition(text: str, label: str) -> re.Match[str] | None:
    named = [m for m in LINK_DEFINITION.finditer(text) if m["label"].lower() == label.lower()]
    if len(named) > 1:
        fail(f"CHANGELOG.md: [{label}] is defined {len(named)} times")
    return named[0] if named else None


def with_url(text: str, definition: re.Match[str], url: str) -> str:
    return text[: definition.start("url")] + url + text[definition.end("url") :]


def with_new_link(text: str, label: str, url: str) -> str:
    definitions = list(LINK_DEFINITION.finditer(text))
    line = f"[{label}]: {url}\n"
    before = [m for m in definitions if label == "Unreleased" or m["label"].lower() != "unreleased"]
    if before:
        return text[: before[0].start()] + line + text[before[0].start() :]
    if definitions:
        end = definitions[-1].end()
        return text[:end] + "\n" + line.rstrip("\n") + text[end:]
    return text.rstrip("\n") + "\n\n" + line


def released_link(text: str, version: str, heading: re.Match[str], repository: str) -> str:
    tag = f"v{version}"
    definition = link_definition(text, version)
    if definition is None:
        previous = RELEASED_HEADING.search(text, heading.end())
        if previous is None:
            return with_new_link(text, version, f"{repository}/releases/tag/{tag}")
        return with_new_link(text, version, f"{repository}/compare/v{previous['version']}...{tag}")
    if definition["url"].endswith("...HEAD"):
        return with_url(text, definition, definition["url"].removesuffix("HEAD") + tag)
    return text


def dated_changelog(text: str, version: str, date: str, repository: str) -> str:
    """Date the release heading and update version and `[Unreleased]` comparison links."""
    released = [m for m in RELEASED_HEADING.finditer(text) if m["version"] == version]
    if not released:
        first = UNRELEASED_HEADING.search(text)
        if first is None:
            fail(f"CHANGELOG.md: no `## [{version}] - Unreleased` heading to date")
        if first["version"] != version:
            found = first["version"]
            fail(f"CHANGELOG.md: the first unreleased section is [{found}], not [{version}]")
        text = text[: first.start()] + f"## [{version}] - {date}" + text[first.end() :]
        released = [m for m in RELEASED_HEADING.finditer(text) if m["version"] == version]
    text = released_link(text, version, released[0], repository)
    if UNRELEASED_SECTION.search(text):
        url = f"{repository}/compare/v{version}...HEAD"
        unreleased = link_definition(text, "Unreleased")
        text = (
            with_new_link(text, "Unreleased", url)
            if unreleased is None
            else with_url(text, unreleased, url)
        )
    return text


def check_written(
    ws_cargo_text: str,
    cargo_text: str,
    pyproject_text: str,
    lock_text: str,
    init_text: str,
    version: str,
    uv_lock_text: str | None = None,
) -> None:
    declared: dict[str, str] = {
        "Cargo.toml": tomllib.loads(ws_cargo_text)["workspace"]["package"]["version"],
        "crates/ryjin/Cargo.toml": tomllib.loads(cargo_text)["package"]["version"],
        "pyproject.toml": tomllib.loads(pyproject_text)["project"]["version"],
    }
    lock_match = CARGO_LOCK_RYJIN_RE.search(lock_text)
    if lock_match is None:
        fail("Cargo.lock: package `ryjin` entry missing after update")
    declared["Cargo.lock"] = lock_match.group("value")
    if uv_lock_text is not None:
        uv_match = UV_LOCK_RYJIN_RE.search(uv_lock_text)
        if uv_match is None:
            fail("uv.lock: package `ryjin` entry missing after update")
        declared["uv.lock"] = uv_match.group("value")
    py_match = PYTHON_VERSION_RE.search(init_text)
    if py_match is None:
        fail("python/ryjin/__init__.py: `__version__` missing after update")
    declared["python/ryjin/__init__.py"] = py_match.group("value")

    if wrong := {where: value for where, value in declared.items() if value != version}:
        listing = "\n".join(f"  {where}: {value}" for where, value in wrong.items())
        fail(f"these entries do not declare {version}:\n{listing}")


def release_files(root: Path, version: str, changelog_date: str | None) -> dict[Path, str]:
    ws_cargo_p = root / "Cargo.toml"
    cargo_p = root / "crates" / "ryjin" / "Cargo.toml"
    pyproj_p = root / "pyproject.toml"
    lock_p = root / "Cargo.lock"
    uv_lock_p = root / "uv.lock"
    init_p = root / "python" / "ryjin" / "__init__.py"
    chg_p = root / "CHANGELOG.md"

    new_ws_cargo = update_workspace_cargo_toml(ws_cargo_p.read_text(encoding="utf-8"), version)
    new_cargo = update_ryjin_crate_toml(cargo_p.read_text(encoding="utf-8"), version)
    new_pyproj = update_pyproject_toml(pyproj_p.read_text(encoding="utf-8"), version)
    new_lock = update_cargo_lock(lock_p.read_text(encoding="utf-8"), version)
    new_uv_lock = (
        update_uv_lock(uv_lock_p.read_text(encoding="utf-8"), version)
        if uv_lock_p.is_file()
        else None
    )
    new_init = update_python_init(init_p.read_text(encoding="utf-8"), version)
    check_written(
        new_ws_cargo,
        new_cargo,
        new_pyproj,
        new_lock,
        new_init,
        version,
        uv_lock_text=new_uv_lock,
    )

    written: dict[Path, str] = {
        ws_cargo_p: new_ws_cargo,
        cargo_p: new_cargo,
        pyproj_p: new_pyproj,
        lock_p: new_lock,
    }
    if new_uv_lock is not None:
        written[uv_lock_p] = new_uv_lock
    written[init_p] = new_init
    if changelog_date is not None:
        repository = tomllib.loads(new_cargo)["package"]["repository"].rstrip("/")
        changelog = chg_p.read_text(encoding="utf-8")
        written[chg_p] = dated_changelog(changelog, version, changelog_date, repository)
    for rel in PINNED_DOCS:
        doc_p = root / rel
        if not doc_p.is_file():
            continue
        orig = doc_p.read_text(encoding="utf-8")
        updated = PRECOMMIT_REV.sub(lambda m: f"{m.group(1)}{version}", orig)
        updated = ACTION_REF.sub(lambda m: f"{m.group(1)}{version}", updated)
        if updated != orig:
            written[doc_p] = updated
    return written


def release_date(text: str) -> str:
    try:
        if ISO_DATE.fullmatch(text):
            return datetime.date.fromisoformat(text).isoformat()
    except ValueError:
        pass
    raise argparse.ArgumentTypeError(f"not a date in the form YYYY-MM-DD: {text!r}")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("version", help="Release version without leading `v` (e.g. 0.1.0)")
    parser.add_argument(
        "--changelog",
        metavar="DATE",
        type=release_date,
        help="UTC publish date YYYY-MM-DD for CHANGELOG.md",
    )
    parser.add_argument("--root", type=Path, default=ROOT, help="Workspace root directory")
    args = parser.parse_args(argv)
    if not RELEASE_VERSION.fullmatch(args.version):
        fail(
            f"{args.version!r} is not a version in the form MAJOR.MINOR.PATCH, optionally "
            "followed by -alpha.N, -beta.N, or -rc.N"
        )
    root = args.root.resolve()
    if args.changelog is not None:
        declared = manifest_versions(root)[WORKSPACE_VERSION]
        if version_order(declared, WORKSPACE_VERSION) > version_order(args.version, "the release"):
            print(f"{args.version}: the manifests declare the later {declared}; nothing to change.")
            return 0
    changed: list[str] = []
    for path, text in release_files(root, args.version, args.changelog).items():
        if path.read_text(encoding="utf-8") != text:
            path.write_text(text, encoding="utf-8", newline="\n")
            changed.append(path.name)
    print(f"{args.version}: {'wrote ' + ', '.join(changed) if changed else 'nothing to change'}.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
