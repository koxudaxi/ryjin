"""The files that scripts write from sources in the repository.

`build_llms_txt.py` takes its output paths from here, and `prepare_release_draft_artifacts.py`
replaces the diff of each generated file by a summary line when a diff exceeds the reading budget.
A writer refuses to run with an output that is not listed here.

All paths are relative to the repository root and use ``/``.
"""

from __future__ import annotations

from collections.abc import Iterable
from pathlib import Path

LLMS = "docs/llms.txt"
LLMS_FULL = "docs/llms-full.txt"

GENERATED_DIRECTORIES: tuple[str, ...] = ()
GENERATED_FILES = frozenset({LLMS, LLMS_FULL})
PAGES_WITH_GENERATED_PARTS: frozenset[str] = frozenset()


def is_generated(path: str) -> bool:
    """Return whether a script writes the whole file at this repository-relative path."""
    return path.startswith(GENERATED_DIRECTORIES) or path in GENERATED_FILES


def require_listed(root: Path, outputs: Iterable[Path]) -> None:
    """Stop a writer that has an output this module does not list."""
    unlisted = sorted(
        relative
        for output in outputs
        if not is_generated(relative := output.resolve().relative_to(root.resolve()).as_posix())
        and relative not in PAGES_WITH_GENERATED_PARTS
    )
    if unlisted:
        msg = "Not listed in scripts/generated_files.py: " + ", ".join(unlisted)
        raise SystemExit(msg)
