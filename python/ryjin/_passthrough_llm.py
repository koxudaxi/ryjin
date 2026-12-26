"""Pytest plugin enforcing pure JSONL output on `ryjin --llm` passthrough runs."""

from __future__ import annotations

import atexit
import json
import os
import re
import sys
import time
from typing import Any

_REASON = os.environ.get("RYJIN_PASSTHROUGH_REASON", "pytest passthrough")
_PYTHON_PATH = os.environ.get("RYJIN_PASSTHROUGH_PYTHON", sys.executable)
_FULL_TB = os.environ.get("RYJIN_PASSTHROUGH_FULL_TB", "") == "1"
_START_MONOTONIC = time.monotonic()

_real_out: Any = None
_devnull_file: Any = None
_stream_installed = False
_passthrough_emitted = False
_summary_emitted = False

_SECRET_KV_RE = re.compile(
    r"(?i)\b([A-Za-z0-9_]*?(?:secret|token|password|passwd|pwd|api_?key|access_?key|"
    r"private_?key|auth_?token|client_?secret|credential|bearer)[A-Za-z0-9_]*)"
    r"(\s*[:=]\s*)(['\"]?)([^\s'\",;}\]]+)\3"
)
_VALUE_PATTERNS: tuple[re.Pattern[str], ...] = (
    re.compile(r"-----BEGIN [A-Z ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z ]*PRIVATE KEY-----"),
    re.compile(r"\bAKIA[0-9A-Z]{16}\b"),
    re.compile(r"\bASIA[0-9A-Z]{16}\b"),
    re.compile(r"\bgh[pousr]_[A-Za-z0-9_]{20,}\b"),
    re.compile(r"\bgithub_pat_[A-Za-z0-9_]{20,}\b"),
    re.compile(r"\bsk-[A-Za-z0-9_-]{16,}\b"),
    re.compile(r"\b(?:pk|sk)_(?:live|test)_[A-Za-z0-9]{16,}\b"),
    re.compile(r"\bxox[baprs]-[A-Za-z0-9-]{10,}\b"),
    re.compile(r"\beyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\b"),
    re.compile(r"(?i)\bBearer\s+[A-Za-z0-9._~+/=-]{8,}"),
)


def _redact_secrets(text: str) -> str:
    if not text:
        return text
    redacted = _SECRET_KV_RE.sub(r"\1\2\3***REDACTED***\3", text)
    for pat in _VALUE_PATTERNS:
        redacted = pat.sub("***REDACTED***", redacted)
    return redacted


def _install_stdout_isolation() -> None:
    global _real_out, _devnull_file, _stream_installed
    if _stream_installed:
        return
    _stream_installed = True
    try:
        sys.stdout.flush()
    except Exception:
        pass
    try:
        dup_fd = os.dup(1)
        _real_out = os.fdopen(dup_fd, "w", encoding="utf-8", buffering=1)
        _devnull_file = open(os.devnull, "w", encoding="utf-8")
        os.dup2(_devnull_file.fileno(), 1)
        sys.stdout = _devnull_file
    except Exception:
        _real_out = sys.__stdout__ if sys.__stdout__ is not None else sys.stdout


def _emit(event: dict[str, Any]) -> None:
    _install_stdout_isolation()
    target = _real_out if _real_out is not None else sys.stdout
    try:
        target.write(json.dumps(event, ensure_ascii=False) + "\n")
        target.flush()
    except Exception:
        pass


def _emit_passthrough_once() -> None:
    global _passthrough_emitted
    if not _passthrough_emitted:
        _passthrough_emitted = True
        _emit({"t": "passthrough", "reason": _REASON})


def _extract_exc_type(report: Any, raw_msg: str, stage: str) -> str:
    longrepr = getattr(report, "longrepr", None)
    reprcrash = getattr(longrepr, "reprcrash", None)
    if reprcrash is not None:
        msg = getattr(reprcrash, "message", "") or ""
        if ":" in msg:
            cand = msg.split(":", 1)[0].strip()
            if cand and cand.isidentifier():
                return cand
    for line in reversed(raw_msg.splitlines()):
        stripped = line.strip()
        if stripped.startswith("E "):
            body = stripped[2:].strip()
            head = body.split(":", 1)[0].strip()
            if head and head.replace(".", "").isidentifier():
                return head.rsplit(".", 1)[-1]
    if stage == "collect":
        return "CollectError"
    return "AssertionError" if stage == "call" else "Error"


class _PassthroughLlmRecorder:
    def __init__(self) -> None:
        self.passed = 0
        self.failed = 0
        self.skipped = 0
        self.deselected = 0
        self.selected = 0
        self.collected = 0
        self.executed = 0

    def pytest_configure(self, config: Any) -> None:
        _install_stdout_isolation()
        tr = config.pluginmanager.get_plugin("terminalreporter")
        if tr is not None:
            tw = getattr(tr, "_tw", None)
            if tw is not None and _devnull_file is not None:
                tw._file = _devnull_file
        _emit_passthrough_once()

    def pytest_deselected(self, items: list[Any]) -> None:
        self.deselected += len(items)

    def pytest_collection_finish(self, session: Any) -> None:
        items = getattr(session, "items", None) or []
        self.selected = len(items)
        self.collected = self.selected + self.deselected

    def pytest_collectreport(self, report: Any) -> None:
        if getattr(report, "failed", False):
            self.failed += 1
            raw = getattr(report, "longreprtext", None) or str(getattr(report, "longrepr", ""))
            msg = _redact_secrets(raw if _FULL_TB else raw[:1200])
            _emit(
                {
                    "t": "fail",
                    "id": getattr(report, "nodeid", "") or "<collect>",
                    "stage": "collect",
                    "exc_type": _extract_exc_type(report, raw, "collect"),
                    "hit_project_code": False,
                    "msg": msg,
                }
            )

    def pytest_runtest_logreport(self, report: Any) -> None:
        when = getattr(report, "when", "call")
        outcome = getattr(report, "outcome", "")
        if type(report).__name__ == "SubtestReport":
            if outcome == "failed" or getattr(report, "failed", False):
                self.failed += 1
                self._emit_fail(report, when)
            return
        if when == "call":
            self.executed += 1
            if outcome == "passed":
                self.passed += 1
            elif outcome in ("skipped", "xfailed"):
                self.skipped += 1
            elif outcome == "failed" or getattr(report, "failed", False):
                self.failed += 1
                self._emit_fail(report, "call")
        elif when == "setup":
            if outcome == "skipped" or getattr(report, "skipped", False):
                self.skipped += 1
                self.executed += 1
            elif outcome == "failed" or getattr(report, "failed", False):
                self.failed += 1
                self.executed += 1
                self._emit_fail(report, "setup")
        elif when == "teardown":
            if outcome == "failed" or getattr(report, "failed", False):
                self.failed += 1
                self._emit_fail(report, "teardown")

    def _emit_fail(self, report: Any, stage: str) -> None:
        raw = getattr(report, "longreprtext", None) or str(getattr(report, "longrepr", ""))
        msg = _redact_secrets(raw if _FULL_TB else raw[:1200])
        _emit(
            {
                "t": "fail",
                "id": getattr(report, "nodeid", "<unknown>"),
                "stage": stage,
                "exc_type": _extract_exc_type(report, raw, stage),
                "hit_project_code": False,
                "msg": msg,
            }
        )

    def pytest_sessionfinish(self, session: Any, exitstatus: int) -> None:
        global _summary_emitted
        if _summary_emitted:
            return
        _summary_emitted = True
        code = int(exitstatus)
        if code == 5 or (
            self.selected == 0
            and self.passed == 0
            and self.failed == 0
            and self.skipped == 0
            and code == 0
        ):
            status = "no_matching_tests"
        elif self.failed > 0 or code != 0:
            status = "failed"
        else:
            status = "passed"
        wall_ms = round((time.monotonic() - _START_MONOTONIC) * 1000.0, 2)
        _emit(
            {
                "t": "summary",
                "status": status,
                "execution_mode": "passthrough",
                "backend": "pytest-passthrough",
                "python": _PYTHON_PATH,
                "collected": self.collected,
                "selected": self.selected,
                "executed": self.executed,
                "passed": self.passed,
                "failed": self.failed,
                "skipped": self.skipped,
                "fallback_reason": _REASON,
                "wall_ms": wall_ms,
            }
        )


_RECORDER = _PassthroughLlmRecorder()


def _atexit_fallback() -> None:
    global _summary_emitted
    if not _summary_emitted:
        _emit_passthrough_once()
        _summary_emitted = True
        wall_ms = round((time.monotonic() - _START_MONOTONIC) * 1000.0, 2)
        _emit(
            {
                "t": "summary",
                "status": "failed" if _RECORDER.failed > 0 else "no_matching_tests",
                "execution_mode": "passthrough",
                "backend": "pytest-passthrough",
                "python": _PYTHON_PATH,
                "collected": _RECORDER.collected,
                "selected": _RECORDER.selected,
                "executed": _RECORDER.executed,
                "passed": _RECORDER.passed,
                "failed": _RECORDER.failed,
                "skipped": _RECORDER.skipped,
                "fallback_reason": _REASON,
                "wall_ms": wall_ms,
            }
        )


_install_stdout_isolation()
atexit.register(_atexit_fallback)


def pytest_configure(config: Any) -> None:
    _RECORDER.pytest_configure(config)


def pytest_deselected(items: list[Any]) -> None:
    _RECORDER.pytest_deselected(items)


def pytest_collection_finish(session: Any) -> None:
    _RECORDER.pytest_collection_finish(session)


def pytest_collectreport(report: Any) -> None:
    _RECORDER.pytest_collectreport(report)


def pytest_runtest_logreport(report: Any) -> None:
    _RECORDER.pytest_runtest_logreport(report)


def pytest_sessionfinish(session: Any, exitstatus: int) -> None:
    _RECORDER.pytest_sessionfinish(session, exitstatus)
