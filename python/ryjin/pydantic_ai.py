"""Optional Pydantic AI capability and tool wrappers for `ryjin`."""

from __future__ import annotations

import asyncio
import json
import os
import subprocess
from collections.abc import Mapping, Sequence
from pathlib import Path
from typing import Any

from ryjin import find_ryjin_binary

try:
    from pydantic_ai.capabilities import AbstractCapability as _BaseCapability
except ImportError:

    class _BaseCapability:  # type: ignore[no-redef]
        """Standalone fallback base class when `pydantic-ai` is not installed."""

        def get_instructions(self) -> str | None:
            return None

        def get_toolset(self) -> Any:
            return None

        async def after_tool_execute(
            self,
            ctx: Any,
            *,
            call: Any,
            tool_def: Any,
            args: Any,
            result: Any,
        ) -> Any:
            return result


RYJIN_AGENT_INSTRUCTIONS = (
    "Follow the Red-Green-Verify loop without adding print() statements for debugging. "
    "Red: write a failing test and run ryjin_test(paths=..., expect_red=True, include_locals=True) "
    "to confirm red_status == 'valid_red' (exit 0) before editing implementation code. "
    "Green: implement the minimal fix and run ryjin_test(last_failed=True, include_locals=True); "
    "use ryjin_probe to inspect runtime locals without modifying source files. "
    "Verify: run ryjin_test(affected=True) to check related tests."
)

_READ_ONLY_PREFIXES = (
    "read_",
    "view_",
    "grep",
    "search",
    "list_",
    "glob",
)

_EDIT_NAME_SUBSTRINGS = (
    "edit",
    "write",
    "patch",
    "replace",
    "create",
    "save",
    "modify",
    "update",
    "apply_diff",
)

_PATH_ARG_KEYS = (
    "path",
    "file_path",
    "filepath",
    "filename",
    "target_file",
    "paths",
    "files",
    "file_paths",
)

__all__ = [
    "RYJIN_AGENT_INSTRUCTIONS",
    "RyjinCapability",
    "ryjin_probe",
    "ryjin_test",
]


def _parse_jsonl_output(
    stdout: str,
    stderr: str,
    returncode: int,
) -> list[dict[str, Any]]:
    events: list[dict[str, Any]] = []
    non_json_lines: list[str] = []

    for raw_line in stdout.splitlines():
        line = raw_line.strip()
        if not line:
            continue
        try:
            parsed = json.loads(line)
        except json.JSONDecodeError:
            non_json_lines.append(line)
            continue
        if isinstance(parsed, dict):
            events.append(parsed)
        else:
            events.append({"t": "output", "data": parsed})

    if non_json_lines:
        entry: dict[str, Any] = {
            "t": "error",
            "error": "non-JSON output from ryjin",
            "output": "\n".join(non_json_lines),
            "returncode": returncode,
        }
        err_text = stderr.strip()
        if err_text:
            entry["stderr"] = err_text
        events.append(entry)

    if returncode != 0:
        has_failure = any(
            ev.get("t") in ("fail", "error")
            or (
                ev.get("t") == "summary"
                and isinstance(ev.get("failed"), int)
                and not isinstance(ev.get("failed"), bool)
                and ev["failed"] > 0
            )
            or bool(ev.get("cov_fail_under_failed"))
            or ev.get("red_status") in ("unexpected_green", "bad_red")
            for ev in events
        )
        if not has_failure:
            err_msg = stderr.strip() or f"ryjin exited with status {returncode}"
            events.append(
                {
                    "t": "error",
                    "error": err_msg,
                    "returncode": returncode,
                }
            )

    return events


def _run_ryjin_jsonl(
    args: Sequence[str],
    *,
    root: str | Path | None = None,
    binary: str | None = None,
) -> list[dict[str, Any]]:
    try:
        exe = find_ryjin_binary(binary)
    except FileNotFoundError as exc:
        return [{"t": "error", "error": str(exc)}]

    cmd = [exe]
    cwd: str | None = None
    if root is not None:
        root_str = str(root)
        cmd.extend(["--root", root_str])
        cwd = root_str
    cmd.extend(args)

    try:
        proc = subprocess.run(
            cmd,
            cwd=cwd,
            capture_output=True,
            text=True,
            check=False,
        )
    except OSError as exc:
        return [{"t": "error", "error": str(exc)}]

    return _parse_jsonl_output(proc.stdout, proc.stderr, proc.returncode)


def ryjin_test(
    paths: list[str] | None = None,
    keyword: str | None = None,
    affected: bool | list[str] = False,
    include_locals: bool = True,
    expect_red: bool = False,
    last_failed: bool = False,
    *,
    root: str | Path | None = None,
    python: str | None = None,
    binary: str | None = None,
) -> list[dict[str, Any]]:
    """Run pytest suites with `ryjin --llm` and return parsed JSONL events."""
    args: list[str] = []
    if paths:
        args.extend(str(p) for p in paths)
    if keyword:
        args.extend(["-k", keyword])
    if affected is True:
        args.append("--affected")
    elif not isinstance(affected, bool) and affected:
        args.append("--affected")
        args.extend(str(item) for item in affected)
    # Place `--llm` immediately after `--affected` so argument parsing stops cleanly.
    args.append("--llm")
    if include_locals:
        args.append("--locals")
    if expect_red:
        args.append("--expect-red")
    if last_failed:
        args.append("--lf")
    if python:
        args.extend(["--python", str(python)])
    return _run_ryjin_jsonl(args, root=root, binary=binary)


def ryjin_probe(
    target: str,
    test_keyword: str | None = None,
    paths: list[str] | None = None,
    variables: list[str] | None = None,
    max_hits: int = 1,
    *,
    root: str | Path | None = None,
    python: str | None = None,
    binary: str | None = None,
) -> list[dict[str, Any]]:
    """Run a one-shot `sys.monitoring` probe via `ryjin --llm --probe`."""
    if max_hits < 1:
        return [{"t": "error", "error": "max_hits must be >= 1"}]

    args: list[str] = []
    if paths:
        args.extend(str(p) for p in paths)
    if test_keyword:
        args.extend(["-k", test_keyword])
    args.extend(["--llm", "--probe", target])
    if variables:
        cleaned = [item.strip() for item in variables if item.strip()]
        if cleaned:
            args.extend(["--vars", ",".join(cleaned)])
    args.extend(["--max-hits", str(max_hits)])
    if python:
        args.extend(["--python", str(python)])
    return _run_ryjin_jsonl(args, root=root, binary=binary)


def _normalize_py_path(raw_path: str | Path, root: str | Path | None) -> str | None:
    text = str(raw_path).strip()
    if not text or not text.endswith(".py"):
        return None
    if root is None:
        return text
    candidate = Path(text)
    if not candidate.is_absolute():
        return text
    root_abs = Path(os.path.abspath(str(root)))
    cand_abs = Path(os.path.abspath(text))
    try:
        return str(cand_abs.relative_to(root_abs))
    except ValueError:
        return text


def _extract_tool_name(call: Any, tool_def: Any) -> str:
    if tool_def is not None:
        name = getattr(tool_def, "name", None)
        if isinstance(name, str) and name:
            return name
    if call is not None:
        name = getattr(call, "tool_name", None)
        if isinstance(name, str) and name:
            return name
    return ""


def _extract_py_paths(args: Any) -> list[str]:
    if not isinstance(args, Mapping):
        return []
    found: list[str] = []
    for key in _PATH_ARG_KEYS:
        if key not in args:
            continue
        value = args[key]
        if isinstance(value, (str, Path)):
            text = str(value).strip()
            if text.endswith(".py"):
                found.append(text)
        elif isinstance(value, Sequence) and not isinstance(value, (bytes, bytearray)):
            for item in value:
                if isinstance(item, (str, Path)):
                    text = str(item).strip()
                    if text.endswith(".py"):
                        found.append(text)
    return found


def _has_test_failure(events: Sequence[dict[str, Any]]) -> bool:
    for event in events:
        if event.get("t") == "fail":
            return True
        if event.get("t") == "summary":
            failed_count = event.get("failed")
            if (
                isinstance(failed_count, int)
                and not isinstance(failed_count, bool)
                and failed_count > 0
            ):
                return True
    return False


class RyjinCapability(_BaseCapability):
    """Pydantic AI V2 capability exposing `ryjin` test and probe tools."""

    def __init__(
        self,
        root: str | Path | None = None,
        python: str | None = None,
        binary: str | None = None,
        auto_check_edits: bool = True,
        edit_tool_names: frozenset[str] | None = None,
    ) -> None:
        self.root = root
        self.python = python
        self.binary = binary
        self.auto_check_edits = auto_check_edits
        self.edit_tool_names = edit_tool_names
        self._normalized_edit_names = (
            frozenset(name.lower() for name in edit_tool_names)
            if edit_tool_names is not None
            else None
        )

    def get_instructions(self) -> str:
        """Return agent debugging guidance favoring `ryjin` probes over print edits."""
        return RYJIN_AGENT_INSTRUCTIONS

    def get_toolset(self) -> Any:
        """Return a Pydantic AI `FunctionToolset`, or a list of callables standalone."""
        cap_root = self.root
        cap_python = self.python
        cap_binary = self.binary

        def ryjin_test_tool(
            paths: list[str] | None = None,
            keyword: str | None = None,
            affected: bool | list[str] = False,
            include_locals: bool = True,
            expect_red: bool = False,
            last_failed: bool = False,
        ) -> list[dict[str, Any]]:
            """Run pytest tests with `ryjin --llm` and return structured JSONL events."""
            return ryjin_test(
                paths=paths,
                keyword=keyword,
                affected=affected,
                include_locals=include_locals,
                expect_red=expect_red,
                last_failed=last_failed,
                root=cap_root,
                python=cap_python,
                binary=cap_binary,
            )

        def ryjin_probe_tool(
            target: str,
            test_keyword: str | None = None,
            paths: list[str] | None = None,
            variables: list[str] | None = None,
            max_hits: int = 1,
        ) -> list[dict[str, Any]]:
            """Capture runtime locals at a function or file:line using `ryjin --probe`."""
            return ryjin_probe(
                target=target,
                test_keyword=test_keyword,
                paths=paths,
                variables=variables,
                max_hits=max_hits,
                root=cap_root,
                python=cap_python,
                binary=cap_binary,
            )

        ryjin_test_tool.__name__ = "ryjin_test"
        ryjin_probe_tool.__name__ = "ryjin_probe"

        try:
            from pydantic_ai.toolsets import FunctionToolset
        except ImportError:
            return [ryjin_test_tool, ryjin_probe_tool]

        toolset = FunctionToolset()
        toolset.tool_plain(ryjin_test_tool)
        toolset.tool_plain(ryjin_probe_tool)
        return toolset

    def _is_edit_tool(self, tool_name: str) -> bool:
        lower = tool_name.lower()
        if not lower or lower.startswith("ryjin_"):
            return False
        if lower.startswith(_READ_ONLY_PREFIXES):
            return False
        if self._normalized_edit_names is not None:
            return lower in self._normalized_edit_names
        return any(token in lower for token in _EDIT_NAME_SUBSTRINGS)

    def run_affected_for_edited_files(
        self,
        changed_files: Sequence[str | Path],
    ) -> list[dict[str, Any]]:
        """Run `ryjin --affected` with failure locals for edited `.py` files."""
        filtered: list[str] = []
        seen: set[str] = set()
        for raw_file in changed_files:
            normalized = _normalize_py_path(raw_file, self.root)
            if normalized is None or normalized in seen:
                continue
            seen.add(normalized)
            filtered.append(normalized)
        if not filtered:
            return []
        return ryjin_test(
            affected=filtered,
            include_locals=True,
            root=self.root,
            python=self.python,
            binary=self.binary,
        )

    async def after_tool_execute(
        self,
        ctx: Any,
        *,
        call: Any,
        tool_def: Any,
        args: Any,
        result: Any,
    ) -> Any:
        """Automatically verify edited `.py` files and attach failure feedback."""
        if not self.auto_check_edits:
            return result
        tool_name = _extract_tool_name(call, tool_def)
        if not self._is_edit_tool(tool_name):
            return result
        py_files = _extract_py_paths(args)
        if not py_files:
            return result

        events = await asyncio.to_thread(self.run_affected_for_edited_files, py_files)
        if not _has_test_failure(events):
            return result

        if isinstance(result, str):
            block = "\n".join(
                json.dumps(event, separators=(",", ":")) for event in events
            )
            return f"{result}\n\n[ryjin affected test failures]\n{block}"
        if isinstance(result, dict):
            return {**result, "ryjin_feedback": events}
        return {"result": result, "ryjin_feedback": events}
