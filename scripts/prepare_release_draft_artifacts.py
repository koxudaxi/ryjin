"""Prepare Claude's copy of a merged pull request's diff and release baseline for release draft analysis.

The exact diff, its deleted lines, and its changed files stay with the trusted validator. Claude's
copy keeps every line up to 2,000 characters intact, condenses paired long lines, folds unpaired
long lines, and summarises generated/test/other files only when over the reading budget. Every line
written by this script starts with ``⟪ryjin <nonce>⟫`` after the diff sign.
"""

from __future__ import annotations

import argparse
import difflib
import json
import re
import subprocess
from collections import Counter
from collections.abc import Callable, Iterable
from dataclasses import dataclass, field
from itertools import accumulate, groupby
from pathlib import Path

from generated_files import is_generated
from release_draft_common import COMMIT_SHA, MARKER_NAME, json_lines, published_versions

LINE_LIMIT = 2_000
CONTEXT = 160
CONTEXT_HEAD = 320
PIECE = 1_800
BUDGET_CHARACTERS = 400_000
BUDGET_LINES = 12_000
HUNK_CONTEXT_NAMES = 6
HUNK_CONTEXT_LENGTH = 60
HUNK_CONTEXT = re.compile(rb"@@ -\d+(?:,\d+)? \+\d+(?:,\d+)? @@ ?(.*)")
TEST_PATH = re.compile(r"(?:^|/)(?:tests?|__tests__)/|(?:^|/)(?:tests|test_[^/]*|[^/]*_tests?)\.[a-z]+$")
TOKEN = re.compile(r"\\n|\s+|[^\s\\]+|\\")
HUNK = re.compile(rb"@@ -\d+(?:,(\d+))? \+\d+(?:,(\d+))? @@")
NONCE = re.compile(r"[0-9a-f]{16}")
CHANGED_KINDS = frozenset({"old", "new", "marker"})
SIGNS = {"old": ("-", "removed line"), "new": ("+", "added line")}
STATUS_PREFIXES = (
    (b"new file mode ", "added"),
    (b"deleted file mode ", "deleted"),
    (b"rename from ", "renamed"),
    (b"copy from ", "copied"),
)
OPTION = re.compile(r"(?<![\w-])--[a-z0-9]+(?:-[a-z0-9]+)*(?![\w-])")
SUBCOMMAND = re.compile(r"^## `(ryjin [a-z -]+)`$", re.MULTILINE)
EXPERIMENTAL_PAGE = "docs/experimental.md"
BACKTICK_RUN = re.compile(r"`+")

Names = dict[str, str]
PreparedLine = tuple[str, bytes]


@dataclass
class _Line:
    raw: bytes
    text: str
    kind: str


@dataclass
class _FileDiff:
    lines: list[_Line] = field(default_factory=list)

    @property
    def path(self) -> str:
        return self.lines[0].text.rpartition(" b/")[2]


def _pattern_argument(pattern: re.Pattern[str], what: str) -> Callable[[str], str]:
    def parse(value: str) -> str:
        if not pattern.fullmatch(value):
            msg = f"expected {what}"
            raise argparse.ArgumentTypeError(msg)
        return value

    return parse


def _parse_args(argv: list[str] | None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--diff-path", required=True, type=Path)
    parser.add_argument(
        "--merge-sha", required=True, type=_pattern_argument(COMMIT_SHA, "a full commit SHA")
    )
    parser.add_argument(
        "--base-sha", required=True, type=_pattern_argument(COMMIT_SHA, "a full commit SHA")
    )
    parser.add_argument(
        "--releases-path", required=True, type=Path, help="one release per line, from `gh api`"
    )
    parser.add_argument(
        "--nonce", required=True, type=_pattern_argument(NONCE, "16 lowercase hex digits")
    )
    parser.add_argument(
        "--deleted-lines-path", required=True, type=Path, help="the exact diff's deleted lines"
    )
    parser.add_argument(
        "--changed-files-path", required=True, type=Path, help="one JSON record per changed file"
    )
    parser.add_argument("--claude-diff-path", required=True, type=Path)
    parser.add_argument("--claude-deleted-lines-path", required=True, type=Path)
    parser.add_argument("--sections-path", required=True, type=Path)
    parser.add_argument("--repository-path", default=Path(), type=Path)
    return parser.parse_args(argv)


def _parse_diff(lines: list[bytes]) -> list[_FileDiff]:
    files = [_FileDiff()]
    old = new = 0
    for raw in lines:
        if old > 0 or new > 0:
            match raw[:1]:
                case b" ":
                    old, new, kind = old - 1, new - 1, "context"
                case b"-":
                    old, kind = old - 1, "old"
                case b"+":
                    new, kind = new - 1, "new"
                case _:
                    kind = "marker"
        elif hunk := HUNK.match(raw):
            old, new, kind = int(hunk[1] or 1), int(hunk[2] or 1), "hunk"
        else:
            if raw.startswith(b"diff --git "):
                files.append(_FileDiff())
            kind = "header"
        files[-1].lines.append(_Line(raw, raw.decode("utf-8", "surrogateescape"), kind))
    return [file for file in files if file.lines]


def _changed_segments(old: str, new: str) -> list[tuple[int, int, int, int]]:
    shortest = min(len(old), len(new))
    prefix = next((index for index in range(shortest) if old[index] != new[index]), shortest)
    suffix = next(
        (index for index in range(shortest - prefix) if old[-1 - index] != new[-1 - index]),
        shortest - prefix,
    )
    while prefix and not old[prefix - 1].isspace():
        prefix -= 1
    while suffix and not old[len(old) - suffix].isspace():
        suffix -= 1
    old_tokens = TOKEN.findall(old[prefix : len(old) - suffix])
    new_tokens = TOKEN.findall(new[prefix : len(new) - suffix])
    old_offsets = list(accumulate(map(len, old_tokens), initial=prefix))
    new_offsets = list(accumulate(map(len, new_tokens), initial=prefix))
    segments: list[tuple[int, int, int, int]] = []
    matcher = difflib.SequenceMatcher(None, old_tokens, new_tokens, autojunk=False)
    for tag, old_first, old_last, new_first, new_last in matcher.get_opcodes():
        if tag == "equal":
            continue
        segment = (
            old_offsets[old_first],
            old_offsets[old_last],
            new_offsets[new_first],
            new_offsets[new_last],
        )
        if segments and segment[0] - segments[-1][1] <= 2 * CONTEXT:
            previous = segments.pop()
            segment = (previous[0], segment[1], previous[2], segment[3])
        segments.append(segment)
    return segments


def _pieces(prefix: str, label: str, text: str, start: int) -> list[str]:
    chunks = [text[offset : offset + PIECE] for offset in range(0, len(text), PIECE)]
    lines = []
    for number, chunk in enumerate(chunks, 1):
        first = start + (number - 1) * PIECE + 1
        parts = [label] if label else []
        if len(chunks) > 1:
            parts.append(f"piece {number} of {len(chunks)}")
        parts.append(f"characters {first:,}-{first + len(chunk) - 1:,}")
        lines.append(f"{prefix}{', '.join(parts)}: {chunk}")
    return lines


def _marker(nonce: str) -> str:
    return f"⟪{MARKER_NAME} {nonce}⟫"


def _condensed_pair(nonce: str, old: str, new: str) -> tuple[list[str], list[str]]:
    segments = _changed_segments(old, new)
    old_prefix, new_prefix = f"-{_marker(nonce)} ", f"+{_marker(nonce)} "
    old_lines = [
        (
            f"{old_prefix}condensed removed line of {len(old):,} characters, paired with the condensed added line of "
            f"{len(new):,} characters below; changed segments: {len(segments)}, each shown with up to {CONTEXT} "
            "characters of unchanged text around it; the rest of both lines is the same and left out"
        )
    ]
    new_lines = [
        (
            f"{new_prefix}condensed added line of {len(new):,} characters, paired with the condensed removed line "
            f"above; changed segments: {len(segments)}"
        )
    ]
    for number, (old_start, old_end, new_start, new_end) in enumerate(segments, 1):
        label = f"segment {number} of {len(segments)}"
        old_first, new_first = max(0, old_start - CONTEXT), max(0, new_start - CONTEXT)
        old_lines += _pieces(old_prefix, label, old[old_first : old_end + CONTEXT], old_first)
        new_lines += _pieces(new_prefix, label, new[new_first : new_end + CONTEXT], new_first)
    return old_lines, new_lines


def _prepared_line(nonce: str, line: _Line, counts: Counter[str]) -> list[str] | list[bytes]:
    if len(line.text) <= LINE_LIMIT:
        return [line.raw]
    if line.kind == "context":
        counts["shortened"] += 1
        return [
            (
                f" {_marker(nonce)} unchanged context line of {len(line.text) - 1:,} characters; its first "
                f"{CONTEXT_HEAD} are shown: {line.text[1 : CONTEXT_HEAD + 1]}"
            )
        ]
    counts["folded"] += 1
    sign, what = SIGNS.get(line.kind, ("", f"{line.kind} line"))
    text = line.text[len(sign) :]
    prefix = f"{sign}{_marker(nonce)} "
    return [
        f"{prefix}folded {what} of {len(text):,} characters; nothing is left out",
        *_pieces(prefix, "", text, 0),
    ]


def _prepared_file(nonce: str, file: _FileDiff, counts: Counter[str]) -> list[PreparedLine]:
    replaced: dict[int, list[str]] = {}
    for changed, run in groupby(
        enumerate(file.lines), key=lambda item: item[1].kind in CHANGED_KINDS
    ):
        lines = list(run) if changed else []
        long_old = [
            (index, line)
            for index, line in lines
            if line.kind == "old" and len(line.text) > LINE_LIMIT
        ]
        long_new = [
            (index, line)
            for index, line in lines
            if line.kind == "new" and len(line.text) > LINE_LIMIT
        ]
        for (old_index, old_line), (new_index, new_line) in zip(long_old, long_new, strict=False):
            old_lines, new_lines = _condensed_pair(nonce, old_line.text[1:], new_line.text[1:])
            if 2 * sum(map(len, old_lines + new_lines)) > len(old_line.text) + len(new_line.text):
                continue
            replaced[old_index], replaced[new_index] = old_lines, new_lines
            counts["condensed"] += 2
    return [
        (line.kind, item if isinstance(item, bytes) else item.encode("utf-8", "surrogateescape"))
        for index, line in enumerate(file.lines)
        for item in replaced.get(index) or _prepared_line(nonce, line, counts)
    ]


def deleted_lines(lines: Iterable[PreparedLine]) -> bytes:
    return b"".join(raw[1:] + b"\n" for kind, raw in lines if kind == "old")


def changed_files(repository: Path, base_sha: str, merge_sha: str) -> list[dict[str, str | None]]:
    result = subprocess.run(
        ["git", "diff", "--name-status", "-z", "--find-renames", base_sha, merge_sha],
        cwd=repository,
        capture_output=True,
        check=False,
    )
    fields = result.stdout.decode("utf-8", "surrogateescape").split("\0")
    if result.returncode or fields.pop() != "":
        msg = "The changed files of the diff cannot be listed."
        raise SystemExit(msg)
    records: list[dict[str, str | None]] = []
    items = iter(fields)
    for status in items:
        previous = next(items, None) if status.startswith(("R", "C")) else None
        if (path := next(items, None)) is None:
            msg = "The changed files of the diff cannot be listed."
            raise SystemExit(msg)
        records.append({"path": path, "previous_path": previous})
    return records


def _status(file: _FileDiff) -> str:
    return next(
        (
            status
            for prefix, status in STATUS_PREFIXES
            for line in file.lines
            if line.kind == "header" and line.raw.startswith(prefix)
        ),
        "modified",
    )


def _hunk_contexts(file: _FileDiff) -> list[str]:
    names: list[str] = []
    for line in file.lines:
        if line.kind == "hunk" and (match := HUNK_CONTEXT.match(line.raw)):
            name = match[1].decode("utf-8", "replace").strip()[:HUNK_CONTEXT_LENGTH]
            if name and name not in names:
                names.append(name)
    return names


def _summary_line(nonce: str, file: _FileDiff, label: str = "generated file") -> bytes:
    kinds = Counter(line.kind for line in file.lines)
    where = ""
    if label != "generated file":
        names = _hunk_contexts(file)
        shown = "; ".join(names[:HUNK_CONTEXT_NAMES])
        more = f"; and {len(names) - HUNK_CONTEXT_NAMES} more" if len(names) > HUNK_CONTEXT_NAMES else ""
        where = f"; hunks in: {shown}{more}" if names else ""
    return (
        f"{_marker(nonce)} {label} summarised: {file.path} ({_status(file)}, {kinds['new']:,} added and "
        f"{kinds['old']:,} removed lines{where})"
    ).encode("utf-8", "surrogateescape")


def _summarise_over_budget(
    nonce: str, files: list[_FileDiff], prepared: list[list[PreparedLine]]
) -> dict[str, list[str]]:
    sizes = [_measure([raw for _, raw in lines]) for lines in prepared]
    characters, line_count = sum(size[0] for size in sizes), sum(size[1] for size in sizes)

    def over() -> bool:
        return characters > BUDGET_CHARACTERS or line_count > BUDGET_LINES

    def replace(index: int, label: str) -> None:
        nonlocal characters, line_count
        summary = _summary_line(nonce, files[index], label)
        replaced = _measure([summary])
        characters += replaced[0] - sizes[index][0]
        line_count += replaced[1] - sizes[index][1]
        prepared[index] = [("summary", summary)]

    summarised: dict[str, list[str]] = {"generated": [], "test": [], "hand-written": []}
    if not over():
        return summarised
    for index, file in enumerate(files):
        if is_generated(file.path):
            replace(index, "generated file")
            summarised["generated"].append(file.path)
    remaining = [index for index, file in enumerate(files) if not is_generated(file.path)]
    ordered = sorted(
        remaining,
        key=lambda index: (
            not TEST_PATH.search(files[index].path),
            -sizes[index][0],
        ),
    )
    for index in ordered:
        if not over():
            break
        kind = "test" if TEST_PATH.search(files[index].path) else "hand-written"
        replace(index, f"{kind} file")
        summarised[kind].append(files[index].path)
    return summarised


def _measure(lines: list[bytes]) -> tuple[int, int, int]:
    lengths = [len(line.decode("utf-8", "surrogateescape")) for line in lines]
    return sum(lengths) + len(lengths), len(lengths), max(lengths, default=0)


def _git_show(repository: Path, revision: str, path: str) -> str | None:
    result = subprocess.run(
        ["git", "show", f"{revision}:{path}"], cwd=repository, capture_output=True, check=False
    )
    return None if result.returncode else result.stdout.decode("utf-8", "replace")


def subcommands(source: str) -> Names:
    return dict.fromkeys(SUBCOMMAND.findall(source), "")


def options(source: str) -> Names:
    return dict.fromkeys(OPTION.findall(source), "")


REGISTRIES: tuple[tuple[str, tuple[str, ...], Callable[[str], Names]], ...] = (
    ("CLI subcommands", ("docs/cli-reference.md",), subcommands),
    ("Command-line options", ("docs/cli-reference.md",), options),
)


def _registry_names(repository: Path, revision: str) -> list[Names | None]:
    names: list[Names | None] = []
    for _, paths, reader in REGISTRIES:
        sources = [
            source for path in paths if (source := _git_show(repository, revision, path)) is not None
        ]
        names.append(reader("\n".join(sources)) if sources else None)
    return names


def baseline_tag(repository: Path, base_sha: str, releases: list[object]) -> str:
    for _, tag in published_versions(release for release in releases if isinstance(release, dict)):
        result = subprocess.run(
            ["git", "merge-base", "--is-ancestor", f"refs/tags/{tag}", base_sha],
            cwd=repository,
            capture_output=True,
            check=False,
        )
        if result.returncode == 0:
            return tag
    return ""


def _name_lines(names: Names) -> list[str]:
    return [f"  {name}{f' ({names[name]})' if names[name] else ''}" for name in sorted(names)]


def baseline_section(repository: Path, merge_sha: str, tag: str) -> str:
    if not tag:
        return (
            "## Release Baseline\n\nBaseline release: unknown. No published release tag is an ancestor of the base "
            "commit, so nothing is listed as new.\n"
        )
    merge_names, base_names = (
        _registry_names(repository, merge_sha),
        _registry_names(repository, f"refs/tags/{tag}"),
    )
    lines = []
    for (label, _, _), merge, base in zip(REGISTRIES, merge_names, base_names, strict=True):
        if merge is None or base is None:
            lines.append(f"{label}: unavailable (the list cannot be read at one of the two commits)")
            continue
        new_names = {name: merge[name] for name in merge.keys() - base.keys()}
        lines.append(f"{label}:" + ("" if new_names else " none"))
        lines += _name_lines(new_names)
    return (
        f"## Release Baseline\n\nBaseline release: {tag}, the newest published release whose tag is an ancestor of "
        f"the base commit.\n\nThese subcommands and command-line options are present at the merge commit and absent "
        f"at {tag}, so no release has them:\n\n```text\n"
        + "\n".join(lines)
        + "\n```\n"
    )


def experimental_section(repository: Path) -> str:
    try:
        page = (repository / EXPERIMENTAL_PAGE).read_text(encoding="utf-8")
    except FileNotFoundError:
        return (
            "\n## Experimental Features\n\nNo feature is experimental: the trusted checkout has no "
            f"`{EXPERIMENTAL_PAGE}`.\n"
        )
    fence = "`" * max([3, *(len(run) + 1 for run in BACKTICK_RUN.findall(page))])
    return (
        f"\n## Experimental Features\n\nThe experimental features are listed in `{EXPERIMENTAL_PAGE}` of the "
        f"trusted checkout.\n\n{fence}markdown\n{page.strip()}\n{fence}\n"
    )


def _diff_section(
    nonce: str,
    exact: tuple[int, int, int],
    copy: tuple[int, int, int],
    counts: Counter[str],
    summarised: dict[str, list[str]],
) -> str:
    generated = (
        f"- The diff copy was over the reading budget, so {len(summarised['generated']):,} generated file(s) "
        "were replaced by one summary line each.\n"
        if summarised["generated"]
        else "- No generated file was summarised.\n"
    )
    if summarised["test"]:
        generated += (
            f"- {len(summarised['test']):,} test file(s) were replaced by one summary line each.\n"
        )
    if summarised["hand-written"]:
        generated += (
            f"- {len(summarised['hand-written']):,} more file(s) were replaced by one summary line each. "
            "Say in reasoning which of them you could not judge, and report only what the lines you read show.\n"
        )
    return (
        "\n## Prepared Diff\n\n"
        f"Lines of the diff copy starting with `{_marker(nonce)}`, directly or after the diff sign, were written "
        "by the workflow; text of the pull request cannot contain this marker.\n\n"
        f"- Exact diff: {exact[0]:,} characters, {exact[1]:,} lines, longest line {exact[2]:,} characters.\n"
        f"- Diff copy: {copy[0]:,} characters, {copy[1]:,} lines, longest line {copy[2]:,} characters; reading "
        f"budget {BUDGET_CHARACTERS:,} characters and {BUDGET_LINES:,} lines.\n"
        f"- Lines longer than {LINE_LIMIT:,} characters: {counts['condensed']:,} condensed, {counts['folded']:,} "
        f"folded, {counts['shortened']:,} unchanged context lines shortened.\n"
        + generated
    )


def main(argv: list[str] | None = None) -> None:
    args = _parse_args(argv)
    data = args.diff_path.read_bytes()
    if _marker(args.nonce).encode() in data:
        msg = "The diff contains the annotation marker of this run; refusing to prepare it."
        raise SystemExit(msg)
    files = _parse_diff(data.removesuffix(b"\n").split(b"\n"))
    counts: Counter[str] = Counter()
    prepared = [_prepared_file(args.nonce, file, counts) for file in files]
    summarised = _summarise_over_budget(args.nonce, files, prepared)
    copy = [line for lines in prepared for line in lines]
    exact = [(line.kind, line.raw) for file in files for line in file.lines]
    args.claude_diff_path.write_bytes(b"".join(raw + b"\n" for _, raw in copy))
    args.claude_deleted_lines_path.write_bytes(deleted_lines(copy))
    args.deleted_lines_path.write_bytes(deleted_lines(exact))
    args.changed_files_path.write_text(
        "".join(
            json.dumps(record) + "\n"
            for record in changed_files(args.repository_path, args.base_sha, args.merge_sha)
        ),
        encoding="utf-8",
    )
    releases = json_lines(args.releases_path.read_text(encoding="utf-8"))
    tag = baseline_tag(args.repository_path, args.base_sha, releases)
    args.sections_path.write_text(
        baseline_section(args.repository_path, args.merge_sha, tag)
        + experimental_section(args.repository_path)
        + _diff_section(
            args.nonce,
            _measure([raw for _, raw in exact]),
            _measure([raw for _, raw in copy]),
            counts,
            summarised,
        ),
        encoding="utf-8",
    )


if __name__ == "__main__":
    main()
