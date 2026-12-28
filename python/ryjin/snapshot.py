"""Zero-dependency, parallel-safe snapshot helper for `ryjin`."""

from __future__ import annotations

import ast
import math
import os
import sys
import threading
from typing import Any

_UPDATE_ENV = "RYJIN_SNAPSHOT_UPDATE"
_LOCK = threading.Lock()
_UPDATE_MODE: bool = False
_RECORDS: list[dict[str, Any]] = []
_MISSING = object()
_RAW_ENV_DATA = getattr(os.environ, "_data", None)
if isinstance(_RAW_ENV_DATA, dict):
    _ENV_DATA: dict[Any, Any] | None = _RAW_ENV_DATA
    _enc_k = getattr(os.environ, "encodekey", None)
    _enc_v = getattr(os.environ, "encodevalue", None)
    _UPDATE_ENV_KEY: Any = (
        _enc_k(_UPDATE_ENV)
        if callable(_enc_k)
        else (b"RYJIN_SNAPSHOT_UPDATE" if os.name == "posix" else _UPDATE_ENV)
    )
    _UPDATE_ENV_VAL: Any = (
        _enc_v("1")
        if callable(_enc_v)
        else (b"1" if os.name == "posix" else "1")
    )
else:
    _ENV_DATA = None
    _UPDATE_ENV_KEY = _UPDATE_ENV
    _UPDATE_ENV_VAL = "1"


def _is_update_mode() -> bool:
    if _UPDATE_MODE:
        return True
    if _ENV_DATA is not None:
        return _UPDATE_ENV_KEY in _ENV_DATA and _ENV_DATA[_UPDATE_ENV_KEY] == _UPDATE_ENV_VAL
    return os.environ.get(_UPDATE_ENV) == "1"


def _set_update_mode(enabled: bool) -> None:
    global _UPDATE_MODE
    with _LOCK:
        _UPDATE_MODE = bool(enabled)


def _reset_update_mode(enabled: bool) -> None:
    global _UPDATE_MODE
    with _LOCK:
        _UPDATE_MODE = bool(enabled)
        _RECORDS.clear()


def _drain_records() -> list[dict[str, Any]]:
    with _LOCK:
        out = list(_RECORDS)
        _RECORDS.clear()
        return out


def _contains_empty_set(val: Any) -> bool:
    if isinstance(val, set):
        if not val:
            return True
        return any(_contains_empty_set(x) for x in val)
    if isinstance(val, (list, tuple)):
        return any(_contains_empty_set(x) for x in val)
    if isinstance(val, dict):
        return any(_contains_empty_set(k) or _contains_empty_set(v) for k, v in val.items())
    return False


def _format_string_literal(value: str) -> str:
    if "\n" in value and "\r" not in value and '"""' not in value and not value.endswith('"'):
        cand = f'"""{value}"""'
        try:
            parsed = ast.literal_eval(cand)
            if type(parsed) is str and parsed == value:
                return cand
        except (SyntaxError, ValueError):
            pass
    return repr(value)


def _format_literal(value: Any) -> str:
    if value is None:
        return "None"
    if isinstance(value, bool):
        return "True" if value else "False"
    if type(value) is int:
        return repr(value)
    if type(value) is float:
        if not math.isfinite(value):
            raise TypeError(f"ryjin.snapshot() does not support non-finite float: {value!r}")
        return repr(value)
    if type(value) is bytes:
        return repr(value)
    if type(value) is str:
        return _format_string_literal(value)
    if type(value) is list:
        return "[" + ", ".join(_format_literal(item) for item in value) + "]"
    if type(value) is tuple:
        if not value:
            return "()"
        if len(value) == 1:
            return "(" + _format_literal(value[0]) + ",)"
        return "(" + ", ".join(_format_literal(item) for item in value) + ")"
    if type(value) is dict:
        parts = [f"{_format_literal(k)}: {_format_literal(v)}" for k, v in value.items()]
        return "{" + ", ".join(parts) + "}"
    if type(value) is set:
        if not value:
            return "set()"
        items = sorted(
            value,
            key=lambda item: (type(item).__qualname__, _format_literal(item)),
        )
        return "{" + ", ".join(_format_literal(item) for item in items) + "}"
    raise TypeError(
        f"ryjin.snapshot() only supports Python literals (None, bool, int, float, bytes, str, "
        f"list, tuple, dict, set); got {type(value).__name__}"
    )


def format_snapshot_literal(value: Any) -> str:
    """Format a Python value into a valid, round-tripping literal expression."""
    rendered = _format_literal(value)
    if not _contains_empty_set(value):
        parsed = ast.literal_eval(rendered)
        if not _values_strictly_equal(parsed, value):
            raise ValueError(f"snapshot literal failed round-trip check for {value!r}")
    else:
        compile(rendered, "<ryjin-snapshot>", "eval")
    return rendered


def _values_strictly_equal(left: Any, right: Any) -> bool:
    if isinstance(left, bool) or isinstance(right, bool):
        return type(left) is type(right) and left == right
    if type(left) is list and type(right) is list:
        return len(left) == len(right) and all(
            _values_strictly_equal(a, b) for a, b in zip(left, right)
        )
    if type(left) is tuple and type(right) is tuple:
        return len(left) == len(right) and all(
            _values_strictly_equal(a, b) for a, b in zip(left, right)
        )
    if type(left) is dict and type(right) is dict:
        if len(left) != len(right):
            return False
        for k, v in left.items():
            if k not in right:
                return False
            if not _values_strictly_equal(v, right[k]):
                return False
        return True
    if type(left) is set and type(right) is set:
        if len(left) != len(right):
            return False
        try:
            return _format_literal(left) == _format_literal(right)
        except TypeError:
            return left == right
    return type(left) is type(right) and left == right


class _UninitializedSnapshot:
    def _fail(self) -> Any:
        raise AssertionError(
            "Uninitialized ryjin.snapshot(); run `ryjin --snapshot-update` to record the value."
        )

    def __eq__(self, other: object) -> bool:
        return self._fail()

    def __ne__(self, other: object) -> bool:
        return self._fail()

    def __repr__(self) -> str:
        return "snapshot()"


_UNINITIALIZED = _UninitializedSnapshot()


class _SnapshotCapture:
    def __init__(
        self,
        *,
        has_expected: bool,
        expected: Any,
        filename: str,
        lineno: int,
        end_lineno: int | None,
        col_offset: int | None,
    ) -> None:
        self._has_expected = has_expected
        self._expected = expected
        self._filename = filename
        self._lineno = lineno
        self._end_lineno = end_lineno
        self._col_offset = col_offset

    def _record(self, other: Any) -> None:
        formatted = format_snapshot_literal(other)
        needs_write = (not self._has_expected) or (not _values_strictly_equal(other, self._expected))
        record = {
            "file": self._filename,
            "lineno": self._lineno,
            "end_lineno": self._end_lineno,
            "col_offset": self._col_offset,
            "formatted": formatted,
            "needs_write": bool(needs_write),
        }
        with _LOCK:
            _RECORDS.append(record)

    def __eq__(self, other: object) -> bool:
        self._record(other)
        return True

    def __repr__(self) -> str:
        return f"snapshot({self._expected!r})" if self._has_expected else "snapshot()"


def snapshot(value: Any = _MISSING, /, *extra: Any) -> Any:
    """Compare against an inline snapshot value, or record updates under `--snapshot-update`."""
    if extra:
        raise TypeError(f"snapshot() takes at most 1 positional argument ({1 + len(extra)} given)")

    if not _UPDATE_MODE:
        if _ENV_DATA is not None:
            if _UPDATE_ENV_KEY not in _ENV_DATA or _ENV_DATA[_UPDATE_ENV_KEY] != _UPDATE_ENV_VAL:
                return _UNINITIALIZED if value is _MISSING else value
        elif os.environ.get(_UPDATE_ENV) != "1":
            return _UNINITIALIZED if value is _MISSING else value

    frame = sys._getframe(1)
    filename = os.path.realpath(frame.f_code.co_filename)
    lineno = frame.f_lineno
    end_lineno: int | None = None
    col_offset: int | None = None
    lasti = frame.f_lasti
    if lasti >= 0:
        pos_idx = lasti // 2
        positions = list(frame.f_code.co_positions())
        if 0 <= pos_idx < len(positions):
            p_line, p_end_line, p_col, _ = positions[pos_idx]
            if p_line is not None:
                lineno = p_line
                end_lineno = p_end_line
                col_offset = p_col

    has_expected = value is not _MISSING
    return _SnapshotCapture(
        has_expected=has_expected,
        expected=value if has_expected else None,
        filename=filename,
        lineno=lineno,
        end_lineno=end_lineno,
        col_offset=col_offset,
    )


__all__ = ["format_snapshot_literal", "snapshot"]
