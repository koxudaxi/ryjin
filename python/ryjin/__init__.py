"""Companion Python package for the `ryjin` test execution engine."""

from __future__ import annotations

import os
import shutil
import sys
from pathlib import Path

from .snapshot import snapshot

__version__ = "0.2.0"

__all__ = ["__version__", "find_ryjin_binary", "snapshot"]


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
