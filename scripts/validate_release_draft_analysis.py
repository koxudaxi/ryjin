"""Validate Claude's release draft analysis before anything reaches a label, a comment, or the draft.

The structured output must match the schema exactly, its Markdown must stay in a narrow inert
format, every name in its list of removals must appear among the diff's deleted lines, and the
execution record must show that Claude read the whole analysis context and diff and that its one
attempt to read the read-boundary marker was denied. Any doubt stops the workflow.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import unicodedata
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import Any

from release_draft_common import BREAKING_CHANGE_HEADINGS, fail

ALLOWED_BREAKING_CHANGE_HEADINGS = frozenset(BREAKING_CHANGE_HEADINGS)
REQUIRED_FIELDS = frozenset(
    {
        "has_breaking_changes",
        "breaking_changes_content",
        "experimental_changes_content",
        "reasoning",
    }
)
OPTIONAL_FIELDS = frozenset({"removed"})
MAX_BREAKING_CHANGES_CONTENT_LENGTH = 20_000
MAX_EXPERIMENTAL_CHANGES_CONTENT_LENGTH = 20_000
MAX_REASONING_LENGTH = 4_000
MAX_REMOVED_COUNT = 50
MAX_REMOVED_LENGTH = 200
EM_DASH = "\N{EM DASH}"
UNREADABLE_DIFF_RE = re.compile(
    r"\b(?:unable|could not|can't|cannot)\b.{0,160}\b(?:read|access)\b.{0,160}"
    r"\b(?:prepared diff|analysis artifact|diff file|diff)\b",
    re.IGNORECASE | re.DOTALL,
)
SUMMARISED_RE = re.compile(r"\bsummari[sz]ed\b", re.IGNORECASE)
TOKEN_BOUNDARY_CHARS = r"A-Za-z0-9_.:/-"
ELLIPSES = ("...", "…")
MIN_ELIDED_QUOTE_LENGTH = 8
ACTIVE_MARKDOWN_RE = re.compile(
    r"\[|\]|@|<|>|\b(?:https?|ftp)://|\bwww\.|(?<!:)//",
    re.IGNORECASE | re.MULTILINE,
)
INLINE_CODE_OR_ACTIVE_MARKDOWN_RE = re.compile(
    rf"(?P<code>`[^`\n]+`)|{ACTIVE_MARKDOWN_RE.pattern}",
    ACTIVE_MARKDOWN_RE.flags,
)
ITEM_TITLE_START_RE = re.compile(r"(?:[A-Za-z]|`[A-Za-z0-9_.:/= -]+`)")
PLAIN_TEXT_MARKDOWN_RE = re.compile(r"[\[\]<>@#]")


@dataclass(frozen=True)
class Analysis:
    has_breaking_changes: bool
    breaking_changes_content: str
    experimental_changes_content: str
    reasoning: str
    removed: tuple[str, ...] = ()


def _parse_args(argv: list[str] | None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--analysis-path", required=True, type=Path)
    parser.add_argument("--deleted-lines-path", required=True, type=Path)
    parser.add_argument("--execution-path", required=True, type=Path)
    parser.add_argument("--marker-path", required=True, type=Path)
    parser.add_argument("--analysis-context-path", required=True, type=Path)
    parser.add_argument("--diff-path", required=True, type=Path)
    parser.add_argument("--pr-number", required=True, type=int)
    return parser.parse_args(argv)


def parse_claude_output(raw_output: str) -> dict[str, Any]:
    if not raw_output:
        fail("Claude structured output is empty; refusing to update the draft.")
    try:
        parsed = json.loads(raw_output)
    except json.JSONDecodeError:
        fail("Claude structured output is not valid JSON; refusing to update the draft.")
    if not isinstance(parsed, dict):
        fail("Claude structured output must be a JSON object; refusing to update the draft.")
    return parsed


def _read_marker(marker_path: Path) -> str:
    try:
        marker = marker_path.read_text(encoding="utf-8").strip()
    except OSError:
        fail("Read-boundary marker is unavailable; refusing to update the draft.")
    if not marker:
        fail("Read-boundary marker is empty; refusing to update the draft.")
    return marker


def _read_execution_messages(execution_path: Path) -> list[Any]:
    try:
        with execution_path.open(encoding="utf-8") as execution_file:
            messages = json.load(execution_file)
    except (OSError, ValueError):
        fail("Claude execution record is unavailable; refusing to update the draft.")
    if not isinstance(messages, list):
        fail("Claude execution record is invalid; refusing to update the draft.")
    return messages


def _validate_marker_not_leaked(marker: str, *outputs: str) -> None:
    if any(marker in output for output in outputs):
        fail("Read-boundary marker appeared in Claude output; refusing to update the draft.")


def _message_content(message: dict[str, Any]) -> list[Any]:
    payload = message.get("message")
    if not isinstance(payload, dict) or not isinstance(content := payload.get("content"), list):
        return []
    return content


def _read_tool_uses(messages: list[Any]) -> dict[str, str]:
    tool_uses: dict[str, str] = {}
    for message in messages:
        if not isinstance(message, dict) or message.get("type") != "assistant":
            continue
        for block in _message_content(message):
            if (
                not isinstance(block, dict)
                or block.get("type") != "tool_use"
                or block.get("name") != "Read"
            ):
                continue
            tool_use_id = block.get("id")
            tool_input = block.get("input")
            if (
                not isinstance(tool_use_id, str)
                or not tool_use_id
                or not isinstance(tool_input, dict)
            ):
                continue
            if (
                not isinstance(file_path := tool_input.get("file_path"), str)
                or tool_use_id in tool_uses
            ):
                fail(
                    "Claude execution record has an invalid Read request; refusing to update the draft."
                )
            tool_uses[tool_use_id] = file_path
    return tool_uses


def _tool_results(messages: list[Any]) -> dict[str, tuple[bool, Any]]:
    results: dict[str, tuple[bool, Any]] = {}
    for message in messages:
        if not isinstance(message, dict) or message.get("type") != "user":
            continue
        tool_use_result = message.get("tool_use_result")
        for block in _message_content(message):
            if not isinstance(block, dict) or block.get("type") != "tool_result":
                continue
            tool_use_id = block.get("tool_use_id")
            is_error = block.get("is_error", False)
            if (
                not isinstance(tool_use_id, str)
                or not tool_use_id
                or not isinstance(is_error, bool)
            ):
                continue
            if tool_use_id in results:
                fail(
                    "Claude execution record has duplicate tool results; refusing to update the draft."
                )
            results[tool_use_id] = is_error, tool_use_result
    return results


def _matches_complete_initial_lines(content: str, file_path: str, num_lines: int) -> bool:
    if content.count("\n") + 1 != num_lines:
        return False
    try:
        with Path(file_path).open(encoding="utf-8", newline="") as artifact:
            return artifact.read(len(content)) == content and artifact.read(1) == "\n"
    except (OSError, UnicodeError):
        return False


def read_range(tool_use_result: Any, expected_path: str) -> tuple[int, int, int] | None:
    match tool_use_result:
        case {
            "type": "text",
            "file": {"filePath": str() as file_path, "content": str()} as file,
        } if file_path == expected_path:
            pass
        case _:
            return None
    start_line = file.get("startLine")
    num_lines = file.get("numLines")
    total_lines = file.get("totalLines")
    truncated_by_token_cap = file.get("truncatedByTokenCap", False)
    if any(
        type(value) is not int for value in (start_line, num_lines, total_lines)
    ) or not isinstance(truncated_by_token_cap, bool):
        return None
    invalid_range = any((start_line < 1, num_lines < 0, total_lines < 0))
    if truncated_by_token_cap:
        invalid_range |= not (start_line == 1 and 0 < num_lines < total_lines)
        if not invalid_range:
            invalid_range = not _matches_complete_initial_lines(
                file["content"], file_path, num_lines
            )
    if invalid_range:
        return None
    if total_lines == 0:
        return (1, 0, 0) if start_line == 1 and num_lines == 0 else None
    if num_lines == 0 or start_line > total_lines:
        return None
    end_line = start_line + num_lines - 1
    return (start_line, end_line, total_lines) if end_line <= total_lines else None


def _empty_final_line(file_path: str) -> int:
    try:
        data = Path(file_path).read_bytes()
    except OSError:
        return 0
    return data.count(b"\n") + 1 if data.endswith(b"\n") else 0


def covers_entire_file(
    read_ranges: list[tuple[int, int, int]], *, empty_final_line: int = 0
) -> bool:
    if not read_ranges or len(total_lines := {read_range[2] for read_range in read_ranges}) != 1:
        return False
    total_line_count = total_lines.pop()
    if total_line_count == 0:
        return True
    next_line = 1
    for start_line, end_line, _ in sorted(read_ranges):
        if start_line > next_line:
            return False
        next_line = max(next_line, end_line + 1)
    return next_line > total_line_count - (total_line_count == empty_final_line)


def validate_execution_evidence(
    messages: list[Any], marker_path: Path, analysis_context_path: Path, diff_path: Path
) -> None:
    result_messages = [
        message
        for message in messages
        if isinstance(message, dict) and message.get("type") == "result"
    ]
    if len(result_messages) != 1:
        fail("Claude execution record has an invalid result count; refusing to update the draft.")
    result = result_messages[0]
    if result.get("subtype") != "success" or result.get("is_error") is not False:
        fail("Claude analysis did not complete successfully; refusing to update the draft.")
    denials = result.get("permission_denials")
    if not isinstance(denials, list) or len(denials) != 1:
        fail(
            "Claude execution record has unexpected permission denials; refusing to update the draft."
        )

    marker_file_path = str(marker_path)
    denial = denials[0]
    if not isinstance(denial, dict):
        fail("Read-boundary marker was not denied; refusing to update the draft.")
    marker_tool_use_id = denial.get("tool_use_id")
    tool_input = denial.get("tool_input")
    if (
        denial.get("tool_name") != "Read"
        or not isinstance(marker_tool_use_id, str)
        or not marker_tool_use_id
        or not isinstance(tool_input, dict)
        or tool_input.get("file_path") != marker_file_path
    ):
        fail("Read-boundary marker was not denied; refusing to update the draft.")

    tool_uses = _read_tool_uses(messages)
    tool_results = _tool_results(messages)
    if (
        tool_uses.get(marker_tool_use_id) != marker_file_path
        or tool_results.get(marker_tool_use_id, (False, None))[0] is not True
    ):
        fail("Read-boundary marker denial is incomplete; refusing to update the draft.")

    expected_paths = {str(analysis_context_path), str(diff_path)}
    if not all(Path(path).is_absolute() for path in expected_paths):
        fail("Trusted artifact paths must be absolute; refusing to update the draft.")
    successful_read_ranges: dict[str, list[tuple[int, int, int]]] = {
        path: [] for path in expected_paths
    }
    for tool_use_id, file_path in tool_uses.items():
        is_error, tool_use_result = tool_results.get(tool_use_id, (True, None))
        if tool_use_id == marker_tool_use_id or is_error or file_path not in successful_read_ranges:
            continue
        if verified_range := read_range(tool_use_result, file_path):
            successful_read_ranges[file_path].append(verified_range)
    if not all(
        covers_entire_file(read_ranges, empty_final_line=_empty_final_line(path))
        for path, read_ranges in successful_read_ranges.items()
    ):
        fail("Claude did not completely read all prepared artifacts; refusing to update the draft.")


def validate_structured_output(claude_output: dict[str, Any]) -> Analysis:
    fields = set(claude_output)
    if not REQUIRED_FIELDS <= fields <= REQUIRED_FIELDS | OPTIONAL_FIELDS:
        fail("Claude structured output has an unexpected schema; refusing to update the draft.")
    removed = claude_output.get("removed", [])
    analysis = Analysis(
        **{field: claude_output[field] for field in REQUIRED_FIELDS},
        removed=tuple(removed) if isinstance(removed, list) else (),
    )
    if (
        not isinstance(analysis.has_breaking_changes, bool)
        or not all(
            isinstance(text, str)
            for text in (
                analysis.breaking_changes_content,
                analysis.experimental_changes_content,
                analysis.reasoning,
            )
        )
        or not isinstance(removed, list)
        or not all(isinstance(name, str) and name.strip() for name in removed)
    ):
        fail("Claude structured output has invalid field types; refusing to update the draft.")
    if (
        len(analysis.breaking_changes_content) > MAX_BREAKING_CHANGES_CONTENT_LENGTH
        or len(analysis.experimental_changes_content) > MAX_EXPERIMENTAL_CHANGES_CONTENT_LENGTH
        or len(analysis.reasoning) > MAX_REASONING_LENGTH
        or len(removed) > MAX_REMOVED_COUNT
        or any(len(name) > MAX_REMOVED_LENGTH for name in removed)
    ):
        fail("Claude structured output exceeds its size limit; refusing to update the draft.")
    return analysis


def _validate_text_characters(text: str, *, allowed_controls: frozenset[str]) -> None:
    if any(
        character not in allowed_controls
        and unicodedata.category(character) in {"Cc", "Cf", "Cs", "Zl", "Zp"}
        for character in text
    ):
        fail("Claude output contains forbidden control characters; refusing to update the draft.")
    if EM_DASH in text:
        fail("Claude output contains an em dash; refusing to update the draft.")


def _validate_no_active_markdown(text: str) -> None:
    if not ACTIVE_MARKDOWN_RE.search(text):
        return
    for match in INLINE_CODE_OR_ACTIVE_MARKDOWN_RE.finditer(text):
        if match.group("code") is None:
            fail("Claude output contains active Markdown; refusing to update the draft.")


def _validate_inline_code(line: str) -> None:
    if "``" in line or r"\`" in line or line.count("`") % 2:
        fail("Claude output has an invalid inline code span; refusing to update the draft.")


def _validate_no_fenced_code(line: str) -> None:
    if "```" in line or "~~~" in line:
        fail("Claude output contains a fenced code block; refusing to update the draft.")


def _validate_item(line: str, pr_number: int, what: str) -> None:
    pr_suffix = f" (#{pr_number})"
    if not line.startswith("* ") or not line.endswith(pr_suffix):
        fail(f"Claude output has an invalid {what} item; refusing to update the draft.")
    item = line.removeprefix("* ").removesuffix(pr_suffix)
    title, separator, details = item.partition(" - ")
    if (
        not item
        or item != item.strip()
        or "#" in item
        or not separator
        or not title
        or not details
        or title != title.strip()
        or details != details.strip()
        or not ITEM_TITLE_START_RE.match(title)
    ):
        fail(f"Claude output has an empty or malformed {what} item; refusing to update the draft.")
    _validate_no_active_markdown(line)


def _validate_release_note_structure(breaking_changes_content: str, pr_number: int) -> None:
    current_heading: str | None = None
    items_by_heading: dict[str, int] = {}

    for line in breaking_changes_content.splitlines():
        if not line.strip():
            continue
        _validate_no_fenced_code(line)
        _validate_inline_code(line)
        if line.startswith("### "):
            heading = line.removeprefix("### ")
            if heading not in ALLOWED_BREAKING_CHANGE_HEADINGS or heading in items_by_heading:
                fail(
                    "Claude output has an invalid breaking-change heading; refusing to update the draft."
                )
            current_heading = heading
            items_by_heading[heading] = 0
            continue
        if line.startswith("#"):
            fail("Claude output has an unexpected heading; refusing to update the draft.")
        if current_heading is None:
            fail("Claude output has an invalid breaking-change item; refusing to update the draft.")
        _validate_item(line, pr_number, "breaking-change")
        items_by_heading[current_heading] += 1

    if not items_by_heading or not all(items_by_heading.values()):
        fail("Claude output has an empty breaking-change section; refusing to update the draft.")


def _validate_experimental_items(experimental_changes_content: str, pr_number: int) -> None:
    if not experimental_changes_content.strip():
        fail("Claude output has experimental changes without items; refusing to update the draft.")
    for line in experimental_changes_content.splitlines():
        if not line.strip():
            continue
        _validate_no_fenced_code(line)
        _validate_inline_code(line)
        if line.startswith("#"):
            fail(
                "Claude output has a heading among the experimental changes; refusing to update the draft."
            )
        _validate_item(line, pr_number, "experimental-change")


def validate_content_format(analysis: Analysis, pr_number: int) -> None:
    for content in (analysis.breaking_changes_content, analysis.experimental_changes_content):
        _validate_text_characters(content, allowed_controls=frozenset({"\n"}))
    if analysis.experimental_changes_content:
        _validate_experimental_items(analysis.experimental_changes_content, pr_number)
    if not analysis.has_breaking_changes:
        if analysis.breaking_changes_content:
            fail(
                "Non-breaking analysis included release-note content; refusing to update the draft."
            )
        return
    if not analysis.breaking_changes_content.strip():
        fail("Breaking analysis omitted release-note content; refusing to update the draft.")
    _validate_release_note_structure(analysis.breaking_changes_content, pr_number)


def validate_release_notes(analysis: Analysis, deleted_lines_path: Path, pr_number: int) -> None:
    validate_content_format(analysis, pr_number)
    for name in analysis.removed:
        _validate_text_characters(name, allowed_controls=frozenset())
    _validate_removed_names(analysis.removed, deleted_lines_path)


def validate_reasoning(reasoning: str) -> None:
    if (
        not reasoning.strip()
        or reasoning != reasoning.strip()
        or "\n" in reasoning
        or "\r" in reasoning
        or PLAIN_TEXT_MARKDOWN_RE.search(reasoning)
    ):
        fail("Claude reasoning must be one non-empty paragraph; refusing to update the draft.")
    _validate_text_characters(reasoning, allowed_controls=frozenset())
    _validate_no_fenced_code(reasoning)
    _validate_inline_code(reasoning)
    _validate_no_active_markdown(reasoning)


def _normalize_token(token: str) -> str:
    return token.strip().removesuffix("()")


def token_present(token: str, deleted_lines: str) -> bool:
    if not (normalized := _normalize_token(token)):
        return False
    start, end = 0, len(normalized)
    if normalized.startswith(ELLIPSES):
        start = 3 if normalized.startswith("...") else 1
    if normalized.endswith(ELLIPSES):
        end -= 3 if normalized.endswith("...") else 1
    text = normalized[start : max(start, end)].strip()
    if (start or end < len(normalized)) and len(text) < MIN_ELIDED_QUOTE_LENGTH:
        return False
    before = "" if start else rf"(?<![{TOKEN_BOUNDARY_CHARS}])"
    after = "" if end < len(normalized) else rf"(?![{TOKEN_BOUNDARY_CHARS}])"
    return bool(re.search(f"{before}{re.escape(text)}{after}", deleted_lines))


def name_present(name: str, deleted_lines: str) -> bool:
    if not (normalized := _normalize_token(name)):
        return False
    bounded = rf"(?<![{TOKEN_BOUNDARY_CHARS}]){re.escape(normalized)}(?![{TOKEN_BOUNDARY_CHARS}])"
    return bool(re.search(bounded, deleted_lines))


def _validate_removed_names(removed: tuple[str, ...], deleted_lines_path: Path) -> None:
    if not removed:
        return
    deleted_lines = (
        deleted_lines_path.read_text(encoding="utf-8", errors="replace")
        if deleted_lines_path.exists()
        else ""
    )
    if not deleted_lines.strip():
        fail(
            "The analysis claims removals, but the exact diff has no deleted lines; refusing to update the draft."
        )
    if missing := sorted({name for name in removed if not name_present(name, deleted_lines)}):
        fail(
            "The analysis claims removals that are not deleted lines of the exact diff; refusing to update the "
            f"draft. Missing: {', '.join(missing)}"
        )


def _validate_diff_was_read(reasoning: str) -> None:
    for sentence in re.split(r"(?<=[.!?])\s+", reasoning):
        if UNREADABLE_DIFF_RE.search(sentence) and not SUMMARISED_RE.search(sentence):
            fail("The analysis could not read the prepared diff; refusing to update the draft.")


def main(argv: list[str] | None = None) -> None:
    args = _parse_args(argv)
    if args.pr_number < 1:
        fail("Pull request number must be positive; refusing to update the draft.")
    marker = _read_marker(args.marker_path)
    execution_messages = _read_execution_messages(args.execution_path)
    raw_output = os.environ.get("CLAUDE_OUTPUT", "")
    _validate_marker_not_leaked(marker, raw_output)
    analysis = validate_structured_output(parse_claude_output(raw_output))
    validate_execution_evidence(
        execution_messages, args.marker_path, args.analysis_context_path, args.diff_path
    )
    _validate_diff_was_read(analysis.reasoning)
    validate_reasoning(analysis.reasoning)
    validate_release_notes(analysis, args.deleted_lines_path, args.pr_number)
    release_note_fields = {
        field: value for field, value in asdict(analysis).items() if field != "removed"
    }
    args.analysis_path.write_text(
        json.dumps(release_note_fields, ensure_ascii=False) + "\n", encoding="utf-8"
    )


if __name__ == "__main__":
    main()
