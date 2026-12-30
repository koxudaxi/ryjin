"""Companion Python package for the `ryjin` test execution engine."""

from __future__ import annotations

import os
import shutil
import subprocess
import sys
from collections.abc import Sequence
from pathlib import Path

from .snapshot import snapshot

__version__ = "0.5.13"

__all__ = ["__version__", "find_ryjin_binary", "main", "snapshot"]

_KNOWN_SUBCOMMANDS = frozenset(
    {
        "collect",
        "affected",
        "daemon",
        "doctor",
        "plan",
        "watch",
        "dev",
        "attach",
        "init",
        "run",
        "help",
    }
)


def _candidate_names() -> tuple[str, ...]:
    if os.name == "nt":
        return ("ryjin.exe", "ryjin")
    return ("ryjin", "ryjin.exe")


def _resolve_explicit(value: str, source: str) -> str:
    candidate = Path(value).expanduser()
    if candidate.is_file():
        return os.path.abspath(candidate)
    found = shutil.which(value)
    if found is not None:
        return found
    raise FileNotFoundError(
        f"ryjin binary specified by {source} was not found: {value!r}"
    )


def find_ryjin_binary(binary: str | None = None) -> str:
    """Locate the `ryjin` CLI executable.

    Resolution order:
    1. Explicit `binary` argument.
    2. `RYJIN_BIN` environment variable.
    3. Executable co-installed next to `sys.executable` (checking `bin`/`Scripts`).
    4. `ryjin` on `PATH`.
    """
    if binary:
        return _resolve_explicit(binary, "binary")

    env_binary = os.environ.get("RYJIN_BIN")
    if env_binary:
        return _resolve_explicit(env_binary, "RYJIN_BIN")

    names = _candidate_names()
    exe_dir = Path(os.path.abspath(sys.executable)).parent
    prefix_dir = Path(os.path.abspath(sys.prefix))
    search_dirs: list[Path] = [
        exe_dir,
        exe_dir / "bin",
        exe_dir / "Scripts",
        prefix_dir / "bin",
        prefix_dir / "Scripts",
    ]
    seen: set[Path] = set()
    for directory in search_dirs:
        if directory in seen:
            continue
        seen.add(directory)
        for name in names:
            candidate = directory / name
            if candidate.is_file():
                return str(candidate)

    for name in names:
        found = shutil.which(name)
        if found is not None:
            return found

    raise FileNotFoundError(
        "Could not locate the `ryjin` executable. Install `ryjin` in this "
        "environment, add it to PATH, or set the RYJIN_BIN environment variable."
    )


def _has_python_flag(argv: Sequence[str]) -> bool:
    for tok in argv:
        if tok == "--":
            return False
        if tok == "--python" or tok.startswith("--python="):
            return True
    return False


def main(args: Sequence[str] | None = None, *, binary: str | None = None) -> int:
    """Invoke the `ryjin` CLI binary and return its exit code.

    When running tests without an explicit `--python` flag, forwards the
    current `sys.executable` via `os.path.abspath` (preserving virtualenv
    symlinks so CPython finds `pyvenv.cfg`).
    """
    argv = list(sys.argv[1:]) if args is None else list(args)
    idx = 0
    while idx < len(argv):
        tok = argv[idx]
        if tok == "--root":
            idx += 2
            continue
        if tok.startswith("--root="):
            idx += 1
            continue
        break

    first = argv[idx] if idx < len(argv) else None
    is_run = first is None or first == "run" or (
        first not in _KNOWN_SUBCOMMANDS and first not in ("--version", "-V", "--help", "-h")
    )
    if is_run and not _has_python_flag(argv):
        py_path = os.path.abspath(sys.executable)
        insert_at = idx + 1 if first == "run" else idx
        argv[insert_at:insert_at] = ["--python", py_path]

    exe = find_ryjin_binary(binary)
    proc = subprocess.run([exe, *argv], check=False)
    return int(proc.returncode)
