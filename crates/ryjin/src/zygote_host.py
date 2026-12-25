"""Ryjin worker host for parallel pytest execution.

Supports a Python 3.14+ sub-interpreter backend (`concurrent.interpreters`) with automatic
fallback to a copy-on-write fork backend (or in-process serial execution when forking is
unavailable), plus authenticated loopback TCP IPC, hard timeouts, deterministic LPT sharding,
subprocess coverage/reachability spooling, compact failure/locals reporting, one-shot
`sys.monitoring` probes, and a built-in DAP debug server.
"""

from __future__ import annotations

import ast
import asyncio
import dis
import gc
import heapq
import hmac
import importlib
import importlib.util
import inspect
import io
import itertools
import json
import linecache
import marshal
import mmap
import os
import pickle
import random
import re
import secrets
import shutil
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
import traceback
import types
from pathlib import Path
from typing import Any

# Disjoint `sys.monitoring` tool slots (never overlap across features).
DEBUGGER_TOOL_ID = 0
PROBE_TOOL_ID = 3
COVERAGE_TOOL_ID = 4

_SECRET_NAME_RE = re.compile(
    r"(token|secret|password|passwd|pwd|key|auth|credential|bearer)",
    re.IGNORECASE,
)
_EXCLUDED_PATH_PARTS = frozenset({".venv", "venv", "site-packages", "_pytest", "pluggy"})
def _canonical_fs_key(path_str: str) -> str:
    real = os.path.realpath(path_str)
    if os.name == "nt":
        if real.startswith("\\\\?\\UNC\\"):
            real = "\\\\" + real[8:]
        elif real.startswith("\\\\?\\"):
            real = real[4:]
        real = os.path.normcase(real)
    return real


_HOST_FILE_REAL = _canonical_fs_key(__file__)


def _normalize_rel_posix(path_str: str, root_real: str) -> str:
    if not path_str:
        return ""
    if not os.path.isabs(path_str):
        norm = path_str.replace("\\", "/").lstrip("./")
        return norm
    real = _canonical_fs_key(path_str)
    root_key = _canonical_fs_key(root_real)
    prefix = root_key if root_key.endswith(os.sep) else root_key + os.sep
    if real.startswith(prefix):
        return real[len(prefix) :].replace("\\", "/")
    if real == root_key:
        return "."
    return path_str.replace("\\", "/")


def _is_excluded_rel_parts(rel_posix: str) -> bool:
    if not rel_posix:
        return True
    parts = rel_posix.split("/")
    if parts[-1] == "zygote_host.py":
        return True
    return any(p in _EXCLUDED_PATH_PARTS for p in parts)


def _is_first_party_file(filename: str | None, root_real: str) -> bool:
    if not filename or filename.startswith("<"):
        return False
    real = _canonical_fs_key(filename)
    if real == _HOST_FILE_REAL:
        return False
    root_key = _canonical_fs_key(root_real)
    prefix = root_key if root_key.endswith(os.sep) else root_key + os.sep
    if not real.startswith(prefix):
        return False
    rel_posix = real[len(prefix) :].replace("\\", "/")
    return not _is_excluded_rel_parts(rel_posix)


def _is_test_rel_path(rel_posix: str) -> bool:
    fname = rel_posix.rsplit("/", 1)[-1]
    return (
        fname == "conftest.py"
        or (fname.startswith("test_") and fname.endswith(".py"))
        or fname.endswith("_test.py")
        or rel_posix.startswith("tests/")
        or rel_posix.startswith("testing/")
    )


def _safe_llm_repr(
    val: Any,
    max_chars: int = 240,
    max_depth: int = 2,
    _depth: int = 0,
) -> str:
    if isinstance(val, dict):
        if _depth >= max_depth:
            return f"{{...({len(val)} items)}}"
        parts: list[str] = []
        for idx, (k, v) in enumerate(val.items()):
            if idx >= 12:
                parts.append(f"...(+{len(val) - idx})")
                break
            ks = str(k)
            if _SECRET_NAME_RE.search(ks):
                vs = "'[REDACTED]'"
            else:
                vs = _safe_llm_repr(v, max_chars=max_chars, max_depth=max_depth, _depth=_depth + 1)
            parts.append(f"{ks!r}: {vs}")
        out = "{" + ", ".join(parts) + "}"
    elif isinstance(val, list):
        if _depth >= max_depth:
            return f"[...({len(val)} items)]"
        parts = []
        for idx, item in enumerate(val):
            if idx >= 12:
                parts.append(f"...(+{len(val) - idx})")
                break
            parts.append(_safe_llm_repr(item, max_chars=max_chars, max_depth=max_depth, _depth=_depth + 1))
        out = "[" + ", ".join(parts) + "]"
    elif isinstance(val, tuple):
        if _depth >= max_depth:
            return f"(...({len(val)} items))"
        parts = []
        for idx, item in enumerate(val):
            if idx >= 12:
                parts.append(f"...(+{len(val) - idx})")
                break
            parts.append(_safe_llm_repr(item, max_chars=max_chars, max_depth=max_depth, _depth=_depth + 1))
        suffix = "," if len(val) == 1 else ""
        out = "(" + ", ".join(parts) + suffix + ")"
    elif isinstance(val, (set, frozenset)):
        if _depth >= max_depth:
            return f"{{...({len(val)} items)}}"
        parts = []
        for idx, item in enumerate(val):
            if idx >= 12:
                parts.append(f"...(+{len(val) - idx})")
                break
            parts.append(_safe_llm_repr(item, max_chars=max_chars, max_depth=max_depth, _depth=_depth + 1))
        out = "{" + ", ".join(parts) + "}"
    else:
        try:
            out = repr(val)
        except Exception:
            out = f"<unreprable {type(val).__name__}>"
    if len(out) > max_chars:
        return out[: max(0, max_chars - 3)] + "..."
    return out


def _redact_var_value(
    name: str,
    val: Any,
    max_chars: int = 240,
    max_depth: int = 2,
) -> str:
    if _SECRET_NAME_RE.search(name):
        return "[REDACTED]"
    return _safe_llm_repr(val, max_chars=max_chars, max_depth=max_depth)


def _snapshot_frame_locals(
    frame: Any,
    filter_vars: set[str] | None = None,
    max_chars: int = 240,
    max_depth: int = 2,
) -> dict[str, dict[str, str]]:
    out: dict[str, dict[str, str]] = {}
    if frame is None:
        return out
    try:
        items = list(frame.f_locals.items())
    except Exception:
        return out
    for k, v in items:
        if k.startswith("__") or k.startswith("@py_") or isinstance(v, types.ModuleType):
            continue
        if filter_vars and k not in filter_vars:
            continue
        out[k] = {
            "type": type(v).__name__,
            "value": _redact_var_value(k, v, max_chars=max_chars, max_depth=max_depth),
        }
    return out


def _extract_tb_locals(
    tb: Any,
    root_real: str,
    max_chars: int = 240,
    max_depth: int = 2,
) -> dict[str, dict[str, str]] | None:
    deepest_fp = None
    test_frame = None
    cur = tb
    try:
        while cur is not None:
            fr = cur.tb_frame
            fn = fr.f_code.co_filename
            if _is_first_party_file(fn, root_real):
                deepest_fp = fr
                if fr.f_code.co_name.startswith("test_"):
                    test_frame = fr
            cur = cur.tb_next
        merged: dict[str, dict[str, str]] = {}
        if test_frame is not None:
            merged.update(_snapshot_frame_locals(test_frame, max_chars=max_chars, max_depth=max_depth))
        if deepest_fp is not None and deepest_fp is not test_frame:
            merged.update(_snapshot_frame_locals(deepest_fp, max_chars=max_chars, max_depth=max_depth))
        return merged or None
    finally:
        cur = None
        deepest_fp = None
        test_frame = None


def _format_llm_traceback(exc_type: Any, exc_val: Any, tb: Any, root_real: str) -> str:
    lines: list[str] = []
    cur = tb
    try:
        while cur is not None:
            fr = cur.tb_frame
            fn = fr.f_code.co_filename
            if _is_first_party_file(fn, root_real):
                rel = _normalize_rel_posix(fn, root_real)
                lineno = cur.tb_lineno
                lines.append(f"{rel}:{lineno} in {fr.f_code.co_name}")
                src = linecache.getline(fn, lineno).strip()
                if src:
                    lines.append(f"  {src[:200]}")
            cur = cur.tb_next
    finally:
        cur = None
    exc_name = getattr(exc_type, "__name__", str(exc_type))
    msg = str(exc_val)
    msg_lines = msg.splitlines()[:6] if msg else []
    if msg_lines:
        lines.append(f"{exc_name}: {msg_lines[0][:240]}")
        for extra in msg_lines[1:]:
            lines.append(extra[:240])
    else:
        lines.append(exc_name)
    return "\n".join(lines)


_PYTEST_FRAME_RE = re.compile(r"^(.+?):(\d+):\s*(?:in\s+(.+))?$")
_STD_TB_FRAME_RE = re.compile(r'^\s*File "(.+?)", line (\d+), in (.+)$')


def _format_llm_longrepr_text(longrepr_text: str, root_real: str) -> str:
    if not longrepr_text:
        return ""
    raw_lines = longrepr_text.splitlines()
    kept_frames: list[str] = []
    error_lines: list[str] = []
    i = 0
    n = len(raw_lines)
    while i < n:
        ln = raw_lines[i]
        m_std = _STD_TB_FRAME_RE.match(ln)
        if m_std:
            fpath, lno, func = m_std.group(1), m_std.group(2), m_std.group(3)
            if _is_first_party_file(fpath, root_real) or (
                not os.path.isabs(fpath) and not _is_excluded_rel_parts(fpath.replace("\\", "/"))
            ):
                rel = _normalize_rel_posix(fpath, root_real)
                kept_frames.append(f"{rel}:{lno} in {func}")
                if i + 1 < n and raw_lines[i + 1].startswith("    "):
                    kept_frames.append(f"  {raw_lines[i + 1].strip()[:200]}")
            i += 2 if (i + 1 < n and raw_lines[i + 1].startswith("    ")) else 1
            continue
        m_py = _PYTEST_FRAME_RE.match(ln)
        if m_py and not ln.startswith(("E ", ">", "_")):
            fpath, lno, func = m_py.group(1), m_py.group(2), (m_py.group(3) or "?")
            full_cand = fpath if os.path.isabs(fpath) else os.path.join(root_real, fpath)
            if _is_first_party_file(full_cand, root_real):
                rel = _normalize_rel_posix(full_cand, root_real)
                kept_frames.append(f"{rel}:{lno} in {func}")
                i += 1
                continue
        if ln.startswith("> "):
            if kept_frames and not kept_frames[-1].startswith("  "):
                kept_frames.append(f"  {ln[2:].strip()[:200]}")
        elif ln.startswith("E "):
            if len(error_lines) < 6:
                error_lines.append(ln[2:].strip()[:240])
        elif i == n - 1 and not error_lines and ln.strip():
            error_lines.append(ln.strip()[:240])
        i += 1
    out = kept_frames + error_lines
    if not out:
        return "\n".join(raw_lines[-4:])[:600]
    return "\n".join(out)


def _iter_module_codes(mod: Any) -> list[types.CodeType]:
    seen_codes: set[int] = set()
    seen_objs: set[int] = set()
    out: list[types.CodeType] = []

    def _visit_code(co: types.CodeType) -> None:
        cid = id(co)
        if cid in seen_codes:
            return
        seen_codes.add(cid)
        out.append(co)
        for const in co.co_consts:
            if isinstance(const, types.CodeType):
                _visit_code(const)

    def _visit_obj(obj: Any, mod_file: str) -> None:
        oid = id(obj)
        if oid in seen_objs:
            return
        seen_objs.add(oid)
        if isinstance(obj, types.CodeType):
            _visit_code(obj)
        elif isinstance(obj, (classmethod, staticmethod)):
            _visit_obj(obj.__func__, mod_file)
        elif isinstance(obj, property):
            if obj.fget is not None:
                _visit_obj(obj.fget, mod_file)
            if obj.fset is not None:
                _visit_obj(obj.fset, mod_file)
            if obj.fdel is not None:
                _visit_obj(obj.fdel, mod_file)
        elif isinstance(obj, (types.FunctionType, types.MethodType)):
            co = getattr(obj, "__code__", None)
            if isinstance(co, types.CodeType):
                _visit_code(co)
            wrapped = getattr(obj, "__wrapped__", None)
            if wrapped is not None:
                _visit_obj(wrapped, mod_file)
        elif isinstance(obj, type):
            if getattr(obj, "__module__", None) != getattr(mod, "__name__", None):
                return
            for val in vars(obj).values():
                _visit_obj(val, mod_file)

    mod_file = getattr(mod, "__file__", None) or ""
    for val in list(vars(mod).values()):
        _visit_obj(val, mod_file)
    return out


def _code_contains_line(code: types.CodeType, target_line: int) -> bool:
    if target_line < code.co_firstlineno:
        return False
    for _, _, line in code.co_lines():
        if line == target_line:
            return True
    return False


class _PostExecLoader:
    def __init__(self, inner: Any, on_module: Any) -> None:
        self._inner = inner
        self._on_module = on_module

    def create_module(self, spec: Any) -> Any:
        cm = getattr(self._inner, "create_module", None)
        return cm(spec) if cm is not None else None

    def exec_module(self, module: Any) -> Any:
        res = self._inner.exec_module(module)
        try:
            self._on_module(module)
        except Exception:
            pass
        return res

    def __getattr__(self, name: str) -> Any:
        return getattr(self._inner, name)


class _RyjinCodeMetaPathFinder:
    _SKIP_PREFIXES = ("_pytest", "pytest", "pluggy", "importlib", "_frozen_importlib", "sys", "os")

    def __init__(self, on_module: Any) -> None:
        self._on_module = on_module
        self._local = threading.local()

    def find_spec(self, fullname: str, path: Any, target: Any = None) -> Any:
        if getattr(self._local, "busy", False) or fullname.startswith(self._SKIP_PREFIXES):
            return None
        self._local.busy = True
        try:
            for finder in list(sys.meta_path):
                if finder is self:
                    continue
                fs = getattr(finder, "find_spec", None)
                if fs is None:
                    continue
                spec = fs(fullname, path, target)
                if spec is not None:
                    if (
                        spec.loader is not None
                        and not isinstance(spec.loader, _PostExecLoader)
                        and spec.origin not in (None, "built-in", "frozen")
                        and hasattr(spec.loader, "exec_module")
                    ):
                        spec.loader = _PostExecLoader(spec.loader, self._on_module)
                    return spec
            return None
        finally:
            self._local.busy = False


def _parse_probe_specs(probes: list[str], root: Path) -> list[dict[str, Any]]:
    specs: list[dict[str, Any]] = []
    for idx, raw in enumerate(probes):
        spec = raw.strip()
        if not spec or ":" not in spec:
            continue
        left, right = spec.rsplit(":", 1)
        if right.isdigit():
            p = Path(left)
            if not p.is_absolute():
                p = root / p
            specs.append({
                "key": f"p{idx}",
                "mode": "line",
                "file": _canonical_fs_key(str(p)),
                "line": int(right),
                "raw": spec,
            })
        else:
            specs.append({
                "key": f"p{idx}",
                "mode": "func",
                "module": left,
                "qualname": right,
                "raw": spec,
            })
    return specs


class _RyjinProbeManager:
    """Zero-edit one-shot probe manager bound exclusively to `PROBE_TOOL_ID = 3`."""

    def __init__(
        self,
        root_real: str,
        specs: list[dict[str, Any]],
        probe_vars: list[str] | None,
        max_hits: int,
    ) -> None:
        self.root_real = root_real
        self.specs = specs
        self.filter_vars = set(probe_vars) if probe_vars else None
        self.max_hits = max(1, int(max_hits))
        self.lock = threading.Lock()
        self.hits: dict[str, int] = {s["key"]: 0 for s in specs}
        self.func_targets: dict[types.CodeType, list[str]] = {}
        self.line_targets: dict[types.CodeType, list[tuple[int, str]]] = {}
        self.code_events: dict[types.CodeType, int] = {}
        self.collected: list[dict[str, Any]] = []
        self._mon: Any = None
        self._installed = False
        self._finder: _RyjinCodeMetaPathFinder | None = None
        self._line_by_file: dict[str, list[dict[str, Any]]] = {}
        self._func_by_mod: dict[str, list[dict[str, Any]]] = {}
        for sp in specs:
            if sp["mode"] == "line":
                self._line_by_file.setdefault(sp["file"], []).append(sp)
            else:
                self._func_by_mod.setdefault(sp["module"], []).append(sp)

    def install(self) -> None:
        if not self.specs:
            return
        mon = getattr(sys, "monitoring", None)
        if mon is None:
            return
        try:
            mon.use_tool_id(PROBE_TOOL_ID, "ryjin_probe")
        except Exception:
            return
        self._mon = mon
        self._installed = True
        disable = mon.DISABLE

        def _capture(code: types.CodeType, lineno: int, frame: Any) -> dict[str, Any]:
            rel = _normalize_rel_posix(code.co_filename, self.root_real)
            stack: list[str] = []
            cur = frame
            while cur is not None and len(stack) < 12:
                if _is_first_party_file(cur.f_code.co_filename, self.root_real):
                    srel = _normalize_rel_posix(cur.f_code.co_filename, self.root_real)
                    stack.append(f"{srel}:{cur.f_lineno} in {cur.f_code.co_name}")
                cur = cur.f_back
            locs = _snapshot_frame_locals(frame, filter_vars=self.filter_vars)
            return {
                "t": "probe",
                "at": f"{rel}:{lineno}",
                "fn": getattr(code, "co_qualname", code.co_name),
                "stack": stack,
                "locals": locs,
            }

        def _update_code_events(code: types.CodeType) -> None:
            ev = 0
            if any(self.hits[k] < self.max_hits for k in self.func_targets.get(code, ())):
                ev |= mon.events.PY_START
            if any(self.hits[k] < self.max_hits for _, k in self.line_targets.get(code, ())):
                ev |= mon.events.LINE
            self.code_events[code] = ev
            try:
                mon.set_local_events(PROBE_TOOL_ID, code, ev)
            except Exception:
                pass

        def _on_start(code: types.CodeType, _offset: int) -> Any:
            keys = self.func_targets.get(code)
            if not keys:
                return disable
            frame = sys._getframe(1)
            fired = False
            with self.lock:
                for key in keys:
                    if self.hits[key] < self.max_hits:
                        self.hits[key] += 1
                        fired = True
                        ev_dict = _capture(code, frame.f_lineno if frame is not None else code.co_firstlineno, frame)
                        ev_dict["_probe_key"] = key
                        self.collected.append(ev_dict)
                still_active = any(self.hits[k] < self.max_hits for k in keys)
                if not still_active:
                    _update_code_events(code)
            return None if (fired and still_active) else (disable if not still_active else None)

        def _on_line(code: types.CodeType, lineno: int) -> Any:
            targets = self.line_targets.get(code)
            if not targets:
                return disable
            matching = [key for tline, key in targets if tline == lineno]
            if not matching:
                return disable
            frame = sys._getframe(1)
            with self.lock:
                for key in matching:
                    if self.hits[key] < self.max_hits:
                        self.hits[key] += 1
                        ev_dict = _capture(code, lineno, frame)
                        ev_dict["_probe_key"] = key
                        self.collected.append(ev_dict)
                still_active = any(self.hits[k] < self.max_hits for _, k in targets)
                if not still_active:
                    _update_code_events(code)
            return None if still_active else disable

        mon.register_callback(PROBE_TOOL_ID, mon.events.PY_START, _on_start)
        mon.register_callback(PROBE_TOOL_ID, mon.events.LINE, _on_line)
        self.scan_loaded_modules()
        self._finder = _RyjinCodeMetaPathFinder(self.bind_module)
        sys.meta_path.insert(0, self._finder)

    def _attach(self, code: types.CodeType, event_flag: int) -> None:
        if not self._installed or self._mon is None:
            return
        cur = self.code_events.get(code, 0)
        nxt = cur | event_flag
        if nxt != cur:
            self.code_events[code] = nxt
            try:
                self._mon.set_local_events(PROBE_TOOL_ID, code, nxt)
            except Exception:
                pass

    def bind_module(self, mod: Any) -> None:
        if not self._installed or mod is None:
            return
        mod_name = getattr(mod, "__name__", "")
        mod_file = getattr(mod, "__file__", None)
        real_file = _canonical_fs_key(mod_file) if mod_file else ""
        func_specs = self._func_by_mod.get(mod_name)
        line_specs = self._line_by_file.get(real_file) if real_file else None
        if not func_specs and not line_specs:
            return
        with self.lock:
            if func_specs:
                for sp in func_specs:
                    if self.hits[sp["key"]] >= self.max_hits:
                        continue
                    obj: Any = mod
                    for part in sp["qualname"].split("."):
                        obj = getattr(obj, part, None)
                        if obj is None:
                            break
                    if isinstance(obj, (staticmethod, classmethod)):
                        obj = obj.__func__
                    elif isinstance(obj, property):
                        obj = obj.fget
                    code = getattr(obj, "__code__", None)
                    if isinstance(code, types.CodeType):
                        lst = self.func_targets.setdefault(code, [])
                        if sp["key"] not in lst:
                            lst.append(sp["key"])
                        self._attach(code, self._mon.events.PY_START)
            if line_specs:
                codes = _iter_module_codes(mod)
                for sp in line_specs:
                    if self.hits[sp["key"]] >= self.max_hits:
                        continue
                    tline = sp["line"]
                    for code in codes:
                        if _code_contains_line(code, tline):
                            lst = self.line_targets.setdefault(code, [])
                            pair = (tline, sp["key"])
                            if pair not in lst:
                                lst.append(pair)
                            self._attach(code, self._mon.events.LINE)

    def scan_loaded_modules(self) -> None:
        for mod in list(sys.modules.values()):
            self.bind_module(mod)

    def results(self) -> list[dict[str, Any]]:
        with self.lock:
            return list(self.collected)

    def uninstall(self) -> None:
        if self._finder is not None:
            try:
                sys.meta_path.remove(self._finder)
            except ValueError:
                pass
            self._finder = None
        if not self._installed or self._mon is None:
            return
        mon = self._mon
        for code in list(self.code_events.keys()):
            try:
                mon.set_local_events(PROBE_TOOL_ID, code, 0)
            except Exception:
                pass
        try:
            mon.register_callback(PROBE_TOOL_ID, mon.events.PY_START, None)
            mon.register_callback(PROBE_TOOL_ID, mon.events.LINE, None)
            mon.free_tool_id(PROBE_TOOL_ID)
        except Exception:
            pass
        self._installed = False
        self._mon = None


def _finalize_probes(raw_probes: list[dict[str, Any]], max_hits: int) -> list[dict[str, Any]]:
    counts: dict[str, int] = {}
    out: list[dict[str, Any]] = []
    limit = max(1, int(max_hits))
    for ev in raw_probes:
        key = ev.get("_probe_key")
        if key is not None:
            c = counts.get(key, 0)
            if c >= limit:
                continue
            counts[key] = c + 1
            clean = {k: v for k, v in ev.items() if k != "_probe_key"}
            out.append(clean)
        else:
            out.append(ev)
    return out


_SUBPROC_SITECUSTOMIZE_PY = r'''
import atexit, importlib, marshal, os, sys, time

_boot_dir = os.environ.get("RYJIN_COV_BOOT_DIR", "")
if _boot_dir and _boot_dir in sys.path:
    sys.path.remove(_boot_dir)

# Chain any downstream sitecustomize module cleanly.
_self_mod = sys.modules.pop("sitecustomize", None)
_self_file = os.path.realpath(__file__)
try:
    _other = importlib.import_module("sitecustomize")
    if getattr(_other, "__file__", None) and os.path.realpath(_other.__file__) == _self_file:
        sys.modules["sitecustomize"] = _self_mod
except Exception:
    if _self_mod is not None:
        sys.modules["sitecustomize"] = _self_mod

_spool_dir = os.environ.get("RYJIN_COV_SPOOL_DIR", "")
_src_root = os.environ.get("RYJIN_COV_SRC_ROOT", "")
_subproc_cov = os.environ.get("RYJIN_SUBPROC_COV", "0") == "1"
_active_test = os.environ.get("RYJIN_ACTIVE_TEST_FILE", "")
_excl_parts = {".venv", "venv", "site-packages", "_pytest", "pluggy"}
_is_ryjin_spawn_worker = len(sys.argv) >= 2 and sys.argv[1] == "--spawn-worker"

if _spool_dir and _src_root and not _is_ryjin_spawn_worker:
    _root_real = os.path.realpath(_src_root)
    _prefix = _root_real if _root_real.endswith(os.sep) else _root_real + os.sep
    _lines = {}
    _reached = set()
    _rel_cache = {}
    _mon = getattr(sys, "monitoring", None)
    _tool_id = 4
    _mon_ok = False

    def _to_rel(fn):
        cached = _rel_cache.get(fn)
        if cached is not None:
            return cached
        if not fn or fn.startswith("<"):
            _rel_cache[fn] = ""
            return ""
        real = os.path.realpath(fn)
        if real == _self_file or not real.startswith(_prefix):
            _rel_cache[fn] = ""
            return ""
        rel = real[len(_prefix):].replace("\\", "/")
        parts = rel.split("/")
        if parts[-1] == "zygote_host.py" or any(p in _excl_parts for p in parts):
            _rel_cache[fn] = ""
            return ""
        _rel_cache[fn] = rel
        return rel

    if _mon is not None:
        try:
            _disable = _mon.DISABLE
            _mon.use_tool_id(_tool_id, "ryjin_subproc_cov")
            if _subproc_cov:
                def _on_line(code, lineno):
                    rel = _to_rel(code.co_filename)
                    if rel:
                        _reached.add(rel)
                        s = _lines.get(rel)
                        if s is None:
                            s = set()
                            _lines[rel] = s
                        s.add(lineno)
                    return _disable

                _mon.register_callback(_tool_id, _mon.events.LINE, _on_line)
                _mon.set_events(_tool_id, _mon.events.LINE)
            else:
                def _on_start(code, _offset):
                    rel = _to_rel(code.co_filename)
                    if rel:
                        _reached.add(rel)
                    return _disable

                _mon.register_callback(_tool_id, _mon.events.PY_START, _on_start)
                _mon.set_events(_tool_id, _mon.events.PY_START)
            _mon_ok = True
        except Exception:
            _mon_ok = False

    def _flush_spool():
        if not _lines and not _reached:
            return
        try:
            payload = marshal.dumps({
                "test_file": _active_test,
                "lines": {k: tuple(sorted(v)) for k, v in _lines.items()},
                "reached": tuple(sorted(_reached)),
            })
            base = os.path.join(_spool_dir, f"spool_{os.getpid()}_{time.time_ns()}.marshal")
            tmp = base + ".tmp"
            with open(tmp, "wb") as f:
                f.write(payload)
            os.replace(tmp, base)
        except Exception:
            pass
        if _mon_ok and _mon is not None:
            try:
                _mon.set_events(_tool_id, 0)
                _mon.free_tool_id(_tool_id)
            except Exception:
                pass

    atexit.register(_flush_spool)
'''


class _SubprocessSpoolEnv:
    _ENV_KEYS = (
        "PYTHONPATH",
        "RYJIN_COV_SPOOL_DIR",
        "RYJIN_COV_BOOT_DIR",
        "RYJIN_COV_SRC_ROOT",
        "RYJIN_SUBPROC_COV",
        "RYJIN_ACTIVE_TEST_FILE",
    )

    def __init__(self, root_real: str, enable_cov: bool, active: bool) -> None:
        self.root_real = root_real
        self.enable_cov = enable_cov
        self.active = active
        self.spool_root: str | None = None
        self.spools_dir: str | None = None
        self._orig_env: dict[str, str | None] = {}

    def __enter__(self) -> _SubprocessSpoolEnv:
        if not self.active:
            return self
        self._orig_env = {k: os.environ.get(k) for k in self._ENV_KEYS}
        self.spool_root = tempfile.mkdtemp(prefix="ryjin_spool_")
        self.spools_dir = os.path.join(self.spool_root, "spools")
        boot_dir = os.path.join(self.spool_root, "boot")
        os.makedirs(self.spools_dir, exist_ok=True)
        os.makedirs(boot_dir, exist_ok=True)
        with open(os.path.join(boot_dir, "sitecustomize.py"), "w", encoding="utf-8") as f:
            f.write(_SUBPROC_SITECUSTOMIZE_PY)
        prev_pp = os.environ.get("PYTHONPATH", "")
        os.environ["PYTHONPATH"] = f"{boot_dir}{os.pathsep}{prev_pp}" if prev_pp else boot_dir
        os.environ["RYJIN_COV_SPOOL_DIR"] = self.spools_dir
        os.environ["RYJIN_COV_BOOT_DIR"] = boot_dir
        os.environ["RYJIN_COV_SRC_ROOT"] = self.root_real
        os.environ["RYJIN_SUBPROC_COV"] = "1" if self.enable_cov else "0"
        return self

    def merge_into(self, cov_out: dict[str, set[int]], dyn_reach_out: dict[str, set[str]]) -> None:
        if not self.active or not self.spools_dir or not os.path.isdir(self.spools_dir):
            return
        for name in os.listdir(self.spools_dir):
            if not name.endswith(".marshal"):
                continue
            fp = os.path.join(self.spools_dir, name)
            try:
                with open(fp, "rb") as f:
                    data = marshal.loads(f.read())
            except Exception:
                continue
            if not isinstance(data, dict):
                continue
            test_file = str(data.get("test_file") or "")
            raw_lines = data.get("lines") or {}
            if self.enable_cov and isinstance(raw_lines, dict):
                for raw_path, lns in raw_lines.items():
                    rel = _normalize_rel_posix(str(raw_path), self.root_real)
                    if rel and not _is_excluded_rel_parts(rel):
                        cov_out.setdefault(rel, set()).update(int(x) for x in lns)
            raw_reached = data.get("reached") or ()
            if test_file and not _is_excluded_rel_parts(test_file):
                for raw_path in raw_reached:
                    rel = _normalize_rel_posix(str(raw_path), self.root_real)
                    if rel and not _is_excluded_rel_parts(rel) and not _is_test_rel_path(rel):
                        dyn_reach_out.setdefault(rel, set()).add(test_file)

    def __exit__(self, *_: Any) -> None:
        if not self.active:
            return
        for k, v in self._orig_env.items():
            if v is None:
                os.environ.pop(k, None)
            else:
                os.environ[k] = v
        if self.spool_root and os.path.isdir(self.spool_root):
            shutil.rmtree(self.spool_root, ignore_errors=True)


def _normalize_cov_hits(raw_cov: dict[str, set[int]], root_real: str) -> dict[str, list[int]]:
    merged: dict[str, set[int]] = {}
    for raw_fn, lines in raw_cov.items():
        if not lines:
            continue
        rel = _normalize_rel_posix(raw_fn, root_real)
        if not rel or os.path.isabs(rel) or _is_excluded_rel_parts(rel):
            continue
        merged.setdefault(rel, set()).update(lines)
    return {k: sorted(v) for k, v in sorted(merged.items())}


def _normalize_dyn_reach(raw_reach: dict[str, set[str]]) -> dict[str, list[str]]:
    return {k: sorted(v) for k, v in sorted(raw_reach.items()) if v}


def _load_unit_durations(root: Path) -> dict[str, float]:
    p = root / ".ryjin_cache" / "durations_v1.json"
    if not p.is_file():
        return {}
    try:
        data = json.loads(p.read_text(encoding="utf-8"))
        if isinstance(data, dict):
            return {
                str(k): float(v)
                for k, v in data.items()
                if isinstance(v, (int, float)) and v >= 0.0
            }
    except Exception:
        pass
    return {}


def _resolve_randomly_seed(root: Path, raw_seed: Any) -> int | None:
    if raw_seed is None or raw_seed == "default":
        return None
    seed_path = root / ".ryjin_cache" / "last_seed.txt"
    if raw_seed == "last":
        try:
            seed_int = int(seed_path.read_text(encoding="utf-8").strip())
        except Exception:
            seed_int = 0
    else:
        try:
            seed_int = int(raw_seed)
        except (TypeError, ValueError):
            return None
    try:
        seed_path.parent.mkdir(parents=True, exist_ok=True)
        seed_path.write_text(f"{seed_int}\n", encoding="utf-8")
    except OSError:
        pass
    return seed_int


def _make_timeout_response(
    backend_label: str,
    actual_workers: int,
    timeout_sec: float,
    collect_ms: float,
    t_exec0: float,
    sym_cases: int,
    direct_cases: int,
    force_daemon_exit: bool = False,
) -> dict[str, Any]:
    res: dict[str, Any] = {
        "ok": True,
        "timed_out": True,
        "backend_used": backend_label,
        "workers_used": actual_workers,
        "passed": 0,
        "failed": 1,
        "skipped": 0,
        "failures": [{
            "node_id": "<timeout>",
            "duration_ms": round(timeout_sec * 1000.0, 2),
            "longrepr": f"Execution exceeded hard wall-clock timeout ({timeout_sec:.2f}s); hung workers were terminated.",
            "locals": None,
        }],
        "probes": [],
        "cov_files_hit": 0,
        "cov_lines_hit": 0,
        "cov_file_lines": {},
        "dyn_reach": {},
        "file_durations_ms": {},
        "collect_ms": collect_ms,
        "exec_ms": round((time.perf_counter() - t_exec0) * 1000.0, 2),
        "sym_cases": sym_cases,
        "direct_cases": direct_cases,
    }
    if force_daemon_exit:
        res["_force_daemon_exit"] = True
    return res

try:
    import fcntl
except ImportError:  # Windows (`nt`) compatibility where PEP 734 runs fork-free
    fcntl = None  # type: ignore[assignment]

try:
    import concurrent.interpreters as _pep734_ci
    import _interpreters as _raw_interpreters
except ImportError:
    _pep734_ci = None  # type: ignore[assignment]
    _raw_interpreters = None  # type: ignore[assignment]


def _create_pep734_subinterpreter() -> Any:
    """Create an isolated sub-interpreter with `allow_daemon_threads=True`."""
    assert _pep734_ci is not None
    if _raw_interpreters is not None and hasattr(_raw_interpreters, "new_config"):
        try:
            cfg = _raw_interpreters.new_config("isolated", allow_daemon_threads=True)
            iid = _raw_interpreters.create(cfg, reqrefs=True)
            return _pep734_ci.Interpreter(iid)
        except Exception:
            pass
    return _pep734_ci.create()


def _eval_kleene_mark(node: ast.AST, static_marks: set[str], allow_unknown: bool = True) -> bool | None:
    if isinstance(node, ast.Expression):
        return _eval_kleene_mark(node.body, static_marks, allow_unknown)
    if isinstance(node, ast.Name):
        if node.id in static_marks:
            return True
        return None if allow_unknown else False
    if isinstance(node, ast.UnaryOp) and isinstance(node.op, ast.Not):
        v = _eval_kleene_mark(node.operand, static_marks, allow_unknown)
        return None if v is None else (not v)
    if isinstance(node, ast.BoolOp) and isinstance(node.op, ast.And):
        unk = False
        for s in node.values:
            v = _eval_kleene_mark(s, static_marks, allow_unknown)
            if v is False:
                return False
            if v is None:
                unk = True
        return None if unk else True
    if isinstance(node, ast.BoolOp) and isinstance(node.op, ast.Or):
        unk = False
        for s in node.values:
            v = _eval_kleene_mark(s, static_marks, allow_unknown)
            if v is True:
                return True
            if v is None:
                unk = True
        return None if unk else False
    return None


def _install_zero_assert_bypass(root: Path, zero_assert_rels: set[str]) -> None:
    if not zero_assert_rels:
        return
    try:
        from _pytest.assertion import rewrite as _rw
    except ImportError:
        return
    if getattr(_rw.AssertionRewritingHook, "_ryjin_patched", False):
        _rw.AssertionRewritingHook._ryjin_zero_set = {str((root / r).resolve()) for r in zero_assert_rels}
        return

    zero_abs = {str((root / r).resolve()) for r in zero_assert_rels}
    orig_exec = _rw.AssertionRewritingHook.exec_module

    def _fast_exec_module(self: Any, module: Any) -> None:
        mfile = getattr(module, "__file__", None)
        if mfile and str(Path(mfile).resolve()) in getattr(_rw.AssertionRewritingHook, "_ryjin_zero_set", ()):
            src = Path(mfile).read_bytes()
            co = compile(src, mfile, "exec", dont_inherit=True)
            exec(co, module.__dict__)
            return
        orig_exec(self, module)

    _rw.AssertionRewritingHook._ryjin_zero_set = zero_abs
    _rw.AssertionRewritingHook._ryjin_patched = True
    _rw.AssertionRewritingHook.exec_module = _fast_exec_module


_CFG_INSTR_CACHE: dict[Any, tuple[list[tuple[int, int, str, Any]], dict[int, int]]] = {}
_UNCOND_JUMPS = frozenset({"JUMP_FORWARD", "JUMP_BACKWARD", "JUMP_BACKWARD_NO_INTERRUPT"})
_TERMINATORS = frozenset({"RETURN_VALUE", "RETURN_CONST", "RAISE_VARARGS", "RERAISE"})
_COND_BRANCHES = frozenset({
    "POP_JUMP_IF_FALSE", "POP_JUMP_IF_TRUE", "POP_JUMP_IF_NONE", "POP_JUMP_IF_NOT_NONE",
    "FOR_ITER", "SEND",
})
_NON_LINE_OPS = frozenset({"RESUME", "NOP", "NOT_TAKEN", "CACHE"})


def _get_cached_code_table(code: Any) -> tuple[list[tuple[int, int, str, Any]], dict[int, int]]:
    cached = _CFG_INSTR_CACHE.get(code)
    if cached is not None:
        return cached
    rows: list[tuple[int, int, str, Any]] = []
    off_to_idx: dict[int, int] = {}
    for ins in dis.get_instructions(code):
        lineno = (ins.positions.lineno or 0) if ins.positions is not None else 0
        if ins.opname in _NON_LINE_OPS:
            lineno = 0
        off_to_idx[ins.offset] = len(rows)
        rows.append((ins.offset, lineno, ins.opname, ins.argval))
    res = (rows, off_to_idx)
    _CFG_INSTR_CACHE[code] = res
    return res


def _reconstruct_lines_from_sparse_offsets(cov_offsets: dict[Any, set[int]]) -> dict[str, set[int]]:
    """Walks straight-line & unconditionally jumped instruction runs from every hit
    `(PY_START | BRANCH_LEFT | BRANCH_RIGHT)` destination offset (`<0.3 ms` warm)."""
    file_lines: dict[str, set[int]] = {}
    for code, seed_offs in cov_offsets.items():
        rows, off_to_idx = _get_cached_code_table(code)
        if not rows:
            continue
        out_set = file_lines.get(code.co_filename)
        if out_set is None:
            out_set = set()
            file_lines[code.co_filename] = out_set

        n_rows = len(rows)
        seen_idx: set[int] = set()
        stack = [off_to_idx[off] for off in seed_offs if off in off_to_idx]
        while stack:
            idx = stack.pop()
            while 0 <= idx < n_rows and idx not in seen_idx:
                seen_idx.add(idx)
                _, lineno, opname, argval = rows[idx]
                if lineno > 0:
                    out_set.add(lineno)
                if opname in _TERMINATORS or opname in _COND_BRANCHES:
                    break
                if opname in _UNCOND_JUMPS:
                    if isinstance(argval, int) and argval in off_to_idx:
                        idx = off_to_idx[argval]
                        continue
                    break
                idx += 1
    return file_lines


class _PassthroughBenchmark:
    """Zero-overhead built-in replacement for `pytest-benchmark`'s `benchmark` fixture."""

    def __init__(self, skip: bool = False) -> None:
        self._skip = skip
        self.extra_info: dict[str, Any] = {}
        self.stats: dict[str, Any] = {}
        self.group: Any = None
        self.name: str | None = None
        self.disabled = True

    def __call__(self, function_to_benchmark: Any, *args: Any, **kwargs: Any) -> Any:
        if self._skip:
            import pytest
            pytest.skip("benchmark skipped")
        return function_to_benchmark(*args, **kwargs)

    def pedantic(
        self,
        target: Any,
        args: tuple[Any, ...] = (),
        kwargs: dict[str, Any] | None = None,
        setup: Any = None,
        rounds: int = 1,
        warmup_rounds: int = 0,
        iterations: int = 1,
    ) -> Any:
        if self._skip:
            import pytest
            pytest.skip("benchmark skipped")
        if setup is not None:
            sres = setup()
            if isinstance(sres, tuple) and len(sres) == 2:
                args, kwargs = sres
        return target(*args, **(kwargs or {}))

    def weave(self, target: Any, lazy: bool = False) -> Any:
        return target


def _make_benchmark_plugin(skip: bool) -> Any:
    import pytest

    class _RyjinPassthroughBenchmarkPlugin:
        @pytest.fixture(name="benchmark")
        def benchmark(self) -> _PassthroughBenchmark:
            return _PassthroughBenchmark(skip=skip)

    return _RyjinPassthroughBenchmarkPlugin()


class _RyjinBuiltinFlagsPlugin:
    """Absorbs `addopts` flags belonging to consolidated plugins
    (`pytest-cov`, `pytest-xdist`, `pytest-split`, `pytest-randomly`, `pytest-benchmark`)
    when `PYTEST_DISABLE_PLUGIN_AUTOLOAD=1` is active, and installs a zero-overhead
    passthrough `benchmark` fixture when external `pytest-benchmark` is absent or disabled."""

    def __init__(
        self,
        benchmark_disable: bool = False,
        benchmark_skip: bool = False,
        benchmark_only: bool = False,
    ) -> None:
        self.ryjin_benchmark_disable = benchmark_disable
        self.ryjin_benchmark_skip = benchmark_skip
        self.ryjin_benchmark_only = benchmark_only

    def pytest_addoption(self, parser: Any) -> None:
        grp = parser.getgroup("ryjin_consolidated_plugins")
        specs: list[tuple[tuple[str, ...], dict[str, Any]]] = [
            (("--cov",), {"action": "append", "default": [], "dest": "ryjin_cov_source"}),
            (("--cov-report",), {"action": "append", "default": [], "dest": "ryjin_cov_report"}),
            (("--cov-config",), {"action": "store", "default": None, "dest": "ryjin_cov_config"}),
            (("--cov-branch",), {"action": "store_true", "default": False, "dest": "ryjin_cov_branch"}),
            (("--cov-fail-under",), {"action": "store", "default": None, "dest": "ryjin_cov_fail_under"}),
            (("--no-cov",), {"action": "store_true", "default": False, "dest": "ryjin_no_cov"}),
            (("--no-cov-on-fail",), {"action": "store_true", "default": False, "dest": "ryjin_no_cov_on_fail"}),
            (("--cov-append",), {"action": "store_true", "default": False, "dest": "ryjin_cov_append"}),
            (("--cov-context",), {"action": "store", "default": None, "dest": "ryjin_cov_context"}),
            (("-n", "--numprocesses"), {"action": "store", "default": None, "dest": "ryjin_numprocesses"}),
            (("--dist",), {"action": "store", "default": None, "dest": "ryjin_dist"}),
            (("--maxprocesses",), {"action": "store", "default": None, "dest": "ryjin_maxprocesses"}),
            (("--splits",), {"action": "store", "default": None, "dest": "ryjin_splits"}),
            (("--group",), {"action": "store", "default": None, "dest": "ryjin_group"}),
            (("--randomly-seed",), {"action": "store", "default": None, "dest": "ryjin_randomly_seed"}),
            (("--randomly-dont-reset-seed",), {"action": "store_true", "default": False}),
            (("--randomly-dont-reorganize",), {"action": "store_true", "default": False}),
            (("--benchmark-columns",), {"action": "store", "default": None}),
            (("--benchmark-group-by",), {"action": "store", "default": None}),
            (("--benchmark-warmup",), {"action": "store", "nargs": "?"}),
            (("--benchmark-disable",), {"action": "store_true", "default": False}),
            (("--benchmark-only",), {"action": "store_true", "default": False}),
            (("--benchmark-skip",), {"action": "store_true", "default": False}),
        ]
        for names, kw in specs:
            clean_kw = {k.strip(): v for k, v in kw.items()}
            if "-n" in names:
                try:
                    grp._addoption(*names, **clean_kw)
                    continue
                except Exception:
                    try:
                        grp.addoption("--numprocesses", **clean_kw)
                    except ValueError:
                        pass
                    continue
            try:
                grp.addoption(*names, **clean_kw)
            except ValueError:
                pass

    def pytest_configure(self, config: Any) -> None:
        existing = {
            line.split(":", 1)[0].split("(", 1)[0].strip()
            for line in (config.getini("markers") or [])
            if isinstance(line, str)
        }
        builtin_markers = [
            ("thread_unsafe", "mark test as thread unsafe (consolidated pytest-run-parallel)"),
            ("timeout", "mark test with execution timeout (consolidated pytest-timeout)"),
            ("benchmark", "mark test as benchmark (consolidated pytest-benchmark)"),
            ("randomly_seed", "set deterministic seed (consolidated pytest-randomly)"),
            ("flaky", "mark test as flaky retry candidate"),
            ("asyncio", "mark async test"),
            ("anyio", "mark anyio async test"),
            ("trio", "mark trio async test"),
        ]
        for mname, mdesc in builtin_markers:
            if mname not in existing:
                config.addinivalue_line("markers", f"{mname}: {mdesc}")

        eff_disable = self.ryjin_benchmark_disable or bool(getattr(config.option, "benchmark_disable", False))
        eff_skip = self.ryjin_benchmark_skip or bool(getattr(config.option, "benchmark_skip", False))
        if (not config.pluginmanager.hasplugin("benchmark")) or eff_disable:
            if not config.pluginmanager.hasplugin("ryjin_builtin_benchmark"):
                config.pluginmanager.register(
                    _make_benchmark_plugin(skip=eff_skip),
                    "ryjin_builtin_benchmark",
                )

    def pytest_collection_modifyitems(self, config: Any, items: list[Any]) -> None:
        eff_only = self.ryjin_benchmark_only or bool(getattr(config.option, "benchmark_only", False))
        if not eff_only:
            return
        keep = []
        deselected = []
        for it in items:
            if "benchmark" in getattr(it, "fixturenames", ()) or it.get_closest_marker("benchmark") is not None:
                keep.append(it)
            else:
                deselected.append(it)
        if deselected:
            config.hook.pytest_deselected(items=deselected)
            items[:] = keep


BUILTIN_SAFE_PLUGINS = {
    "runner", "python", "unittest", "capturemanager", "logging-plugin", "warnings",
    "assertion", "nose", "tmpdir", "monkeypatch", "recwarn", "pastebin", "legacypath",
    "terminalreporter", "lfplugin", "nfplugin", "stepwiseplugin", "cacheprovider",
    "debugging", "faulthandler", "doctest", "junitxml", "setuponly", "setupplan",
    "threadexception", "unraisableexception", "marks", "mark", "main", "session", "skipping",
    "subtests", "ryjin_subinterp_cext_detector",
}


def _repo_has_conftest_hooks(root: Path) -> bool:
    for dirpath, dirnames, filenames in os.walk(root):
        dirnames[:] = [
            dn for dn in dirnames
            if not dn.startswith(".") and dn not in ("__pycache__", "venv", "env", "node_modules", "target", "build", "dist", "site", "docs")
        ]
        if "conftest.py" in filenames:
            try:
                txt = Path(dirpath, "conftest.py").read_text(encoding="utf-8", errors="ignore")
            except OSError:
                return True
            if "def pytest_" in txt:
                return True
    return False


def _configure_sys_path(root: Path) -> None:
    os.chdir(root)
    # Place non-package `tests/` helper directory on sys.path (e.g. Click's `from test_options import ...`)
    tests_dir = root / "tests"
    if tests_dir.is_dir() and not (tests_dir / "__init__.py").exists():
        t_str = str(tests_dir)
        if t_str in sys.path:
            sys.path.remove(t_str)
        sys.path.insert(0, t_str)

    r_str = str(root)
    if r_str in sys.path:
        sys.path.remove(r_str)
    sys.path.insert(0, r_str)

    src_dir = root / "src"
    pkg_bases = [root]
    if src_dir.is_dir():
        s_str = str(src_dir)
        if s_str in sys.path:
            sys.path.remove(s_str)
        sys.path.insert(0, s_str)
        pkg_bases.insert(0, src_dir)
    # Evict any shadowing 3rd-party wheel with the same package name from `.venv/site-packages`
    root_prefix = str(root)
    for base_d in pkg_bases:
        for child in base_d.iterdir():
            if child.name.startswith(".") or child.name in ("tests", "testing", "test", "docs", "doc", "examples", "benchmarks"):
                continue
            pkg_name = child.stem if (base_d != root and child.is_file() and child.suffix == ".py") else (
                child.name if child.is_dir() and (child / "__init__.py").is_file() else None
            )
            if pkg_name and pkg_name in sys.modules:
                loaded_file = getattr(sys.modules[pkg_name], "__file__", "") or ""
                if loaded_file and not loaded_file.startswith(root_prefix):
                    for k in [m for m in sys.modules if m == pkg_name or m.startswith(f"{pkg_name}.")]:
                        sys.modules.pop(k, None)
    host_dir = str(Path(__file__).resolve().parent)
    if host_dir not in sys.path:
        sys.path.append(host_dir)


def _is_mutating_inline_snapshot_mode(mode: str | None) -> bool:
    if not mode:
        return False
    return bool({"create", "fix", "update"} & {m.strip() for m in mode.split(",") if m.strip()})


def _discover_needed_plugins(
    root: Path,
    inline_snapshot_mode: str | None = None,
    has_empty_snapshot_call: bool = False,
    uses_inline_snapshot: bool = False,
) -> list[str]:
    """Load only relevant installed plugins while keeping startup lean (`PYTEST_DISABLE_PLUGIN_AUTOLOAD=1`)."""
    boot_args: list[str] = []
    pyproject = root / "pyproject.toml"
    py_txt = pyproject.read_text(errors="ignore") if pyproject.is_file() else ""
    candidates = [
        ("pytest_mock", True),
        ("pytest_timeout", "timeout" in py_txt),
        ("anyio.pytest_plugin", "anyio" in py_txt),
        ("hypothesis.extra.pytestplugin", "hypothesis" in py_txt and "not property" not in py_txt),
        ("time_machine", "time_machine" in py_txt or "time-machine" in py_txt),
    ]
    for mod_name, needed in candidates:
        if not needed:
            continue
        try:
            if importlib.util.find_spec(mod_name) is not None:
                boot_args.extend(["-p", mod_name])
        except Exception:
            pass
    need_inline_snap = uses_inline_snapshot or inline_snapshot_mode is not None or (
        "inline_snapshot" in py_txt or "inline-snapshot" in py_txt
    )
    if need_inline_snap:
        try:
            if importlib.util.find_spec("inline_snapshot.pytest_plugin") is not None:
                boot_args.extend(["-p", "inline_snapshot.pytest_plugin"])
                if inline_snapshot_mode:
                    boot_args.append(f"--inline-snapshot={inline_snapshot_mode}")
                elif not has_empty_snapshot_call:
                    boot_args.append("--inline-snapshot=disable")
        except Exception:
            pass
    # Load self-hosted `[project.entry-points.pytest11]` plugins declared in pyproject.toml.
    if py_txt and "pytest11" in py_txt:
        try:
            import tomllib
            pdata = tomllib.loads(py_txt)
            ep_11 = (
                pdata.get("project", {}).get("entry-points", {}).get("pytest11", {})
                or pdata.get("tool", {}).get("poetry", {}).get("plugins", {}).get("pytest11", {})
            )
            if isinstance(ep_11, dict):
                for _, target in ep_11.items():
                    if isinstance(target, str):
                        mod_path = target.split(":")[0].strip()
                        if mod_path and mod_path not in boot_args:
                            boot_args.extend(["-p", mod_path])
        except Exception:
            pass
    return boot_args


def _build_session_and_plan(
    root: Path,
    targets: list[str],
    keyword: str | None,
    markexpr: str | None,
    zero_assert_files: list[str],
    n_workers: int,
    in_subinterpreter: bool = False,
    ignores: list[str] | None = None,
    override_ini: list[str] | None = None,
    warnings_filters: list[str] | None = None,
    shard: tuple[int, int] | None = None,
    randomly_seed: int | None = None,
    stateful_order_locked_files: list[str] | None = None,
    benchmark_disable: bool = False,
    benchmark_skip: bool = False,
    benchmark_only: bool = False,
    disable_direct_call: bool = False,
    allow_symbolic_groups: bool = True,
    inline_snapshot_mode: str | None = None,
    has_empty_snapshot_call: bool = False,
    uses_inline_snapshot: bool = False,
    snapshot_update: bool = False,
) -> dict[str, Any]:
    """Collect once in a fresh Session and build the fixture-scope execution plan."""
    t_col0 = time.perf_counter()
    _configure_sys_path(root)
    os.environ["PYTEST_DISABLE_PLUGIN_AUTOLOAD"] = "1"
    mutating_inline_snapshot = _is_mutating_inline_snapshot_mode(inline_snapshot_mode)

    # Guard gc.freeze() inside PEP 734 sub-interpreters on Python 3.14t.
    if in_subinterpreter:
        gc.freeze = lambda: None  # type: ignore[assignment]

    import pytest
    from _pytest.config import _prepareconfig
    from _pytest.mark.structures import ParameterSet
    from _pytest.python import Class, Function, Module, PyCollector
    import _pytest.python as _py_mod

    _install_zero_assert_bypass(root, set(zero_assert_files))

    cli_args: list[str] = []
    # `faulthandler` refuses initialization inside sub-interpreters.
    if in_subinterpreter:
        cli_args.extend(["-p", "no:faulthandler"])
    cli_args.extend([
        *_discover_needed_plugins(
            root,
            inline_snapshot_mode=inline_snapshot_mode,
            has_empty_snapshot_call=has_empty_snapshot_call,
            uses_inline_snapshot=uses_inline_snapshot,
        ),
        "-q",
    ])
    for ig in (ignores or ()):
        cli_args.extend(["--ignore", ig])
    for ov in (override_ini or ()):
        cli_args.extend(["-o", ov])
    for wf in (warnings_filters or ()):
        cli_args.extend(["-W", wf])
    if keyword:
        cli_args.extend(["-k", keyword])
    if markexpr:
        cli_args.extend(["-m", markexpr])
    if targets:
        cli_args.extend(targets)

    class SymbolicParamAxisGroup(pytest.Item):
        def __init__(
            self,
            name: str,
            parent: Any,
            func_obj: Any = None,
            cls_obj: Any = None,
            argnames: tuple[str, ...] | None = None,
            axes: list[Any] | None = None,
            axis_multi: tuple[bool, ...] = (),
            outer_lo: int = 0,
            outer_hi: int = 0,
            slice_cases: int = 0,
            **kw: Any,
        ) -> None:
            super().__init__(name, parent=parent, **kw)
            self.func_obj = func_obj
            self.cls_obj = cls_obj
            self.argnames = argnames
            self.axes = axes or []
            self.axis_multi = axis_multi
            self.outer_lo = outer_lo
            self.outer_hi = outer_hi
            self.slice_cases = slice_cases

        def runtest(self) -> None:
            pass

    subinterp_cext_errors: list[str] = []
    collect_skipped_box = [0]

    class _CollectionMonitor:
        def pytest_collectreport(self, report: Any) -> None:
            if report.skipped:
                collect_skipped_box[0] += 1
            elif report.failed and in_subinterpreter:
                txt = str(report.longrepr)
                if (
                    "does not support loading in subinterpreters" in txt
                    or "single-phase initialization" in txt
                    or "subinterpreters are not supported" in txt
                ):
                    subinterp_cext_errors.append(txt)

    gc.disable()
    orig_genfunctions = PyCollector._genfunctions
    orig_py_collect_file = _py_mod.pytest_collect_file
    detector_plugin = _CollectionMonitor()
    cfg = None
    try:
        cfg = _prepareconfig(
            cli_args,
            plugins=[
                _RyjinBuiltinFlagsPlugin(
                    benchmark_disable=benchmark_disable,
                    benchmark_skip=benchmark_skip,
                    benchmark_only=benchmark_only,
                )
            ],
        )
        cfg._do_configure()
        cfg.pluginmanager.register(detector_plugin, "ryjin_subinterp_cext_detector")

        eff_mark = cfg.option.markexpr or ""
        eff_kw = cfg.option.keyword or ""
        m_ast = ast.parse(eff_mark, mode="eval") if eff_mark else None

        def extract_direct_hooks(hname: str, allowed_args: set[str]) -> tuple[list[tuple[Any, tuple[str, ...]]], list[str]]:
            direct_fns: list[tuple[Any, tuple[str, ...]]] = []
            blocking: list[str] = []
            for impl in getattr(cfg.hook, hname).get_hookimpls():
                pname = impl.plugin_name or ""
                fmod = getattr(impl.function, "__module__", "") or ""
                if (
                    pname in BUILTIN_SAFE_PLUGINS
                    or pname.startswith("_pytest.")
                    or fmod.startswith("_pytest.")
                    or pname.startswith("ryjin_")
                ):
                    continue
                if impl.hookwrapper or impl.wrapper or not set(impl.argnames).issubset(allowed_args):
                    blocking.append(f"{hname}:{pname}")
                else:
                    direct_fns.append((impl.function, tuple(impl.argnames)))
            return direct_fns, blocking

        def has_any_custom_hook(hname: str) -> bool:
            for impl in getattr(cfg.hook, hname).get_hookimpls():
                pname = impl.plugin_name or ""
                fmod = getattr(impl.function, "__module__", "") or ""
                if (
                    pname in BUILTIN_SAFE_PLUGINS
                    or pname.startswith("_pytest.")
                    or fmod.startswith("_pytest.")
                    or pname.startswith("ryjin_")
                ):
                    continue
                return True
            return False

        _DIRECT_CALL_BLOCKED_HOOKS = (
            "pytest_runtest_protocol",
            "pytest_runtest_setup",
            "pytest_runtest_call",
            "pytest_runtest_teardown",
            "pytest_pyfunc_call",
            "pytest_runtest_makereport",
            "pytest_runtest_logreport",
            "pytest_runtest_logstart",
            "pytest_runtest_logfinish",
            "pytest_report_teststatus",
        )

        _, m_b = extract_direct_hooks("pytest_collection_modifyitems", set())
        _, g_b = extract_direct_hooks("pytest_generate_tests", set())
        pre_collect_direct_ok = (not disable_direct_call) and (
            not any(has_any_custom_hook(hn) for hn in _DIRECT_CALL_BLOCKED_HOOKS)
        )
        has_conftest_hooks = _repo_has_conftest_hooks(root)
        has_explicit_node_id = any("::" in t for t in targets)
        can_vectorize = (
            pre_collect_direct_ok
            and allow_symbolic_groups
            and not mutating_inline_snapshot
            and not snapshot_update
            and not has_conftest_hooks
            and not (m_b or g_b)
            and not eff_kw
            and not eff_mark
            and not has_explicit_node_id
            and randomly_seed is None
        )

        sess = pytest.Session.from_config(cfg)
        cfg.hook.pytest_sessionstart(session=sess)
        parent_base = cfg._tmp_path_factory.getbasetemp() if hasattr(cfg, "_tmp_path_factory") else None
        fm = sess._fixturemanager
        raw_fmap = getattr(fm, "_arg2node2fixturedefs", getattr(fm, "_arg2fixturedefs", {}))

        target_slice = 512 if in_subinterpreter else 1500

        def _symbolic_genfunctions(self: Any, name: str, funcobj: Any) -> Any:
            inh_marks = {m.name for m in self.iter_markers()}
            rm = getattr(funcobj, "pytestmark", [])
            if not isinstance(rm, (list, tuple)):
                rm = [rm]
            fn_marks = inh_marks | {m.name for m in rm if hasattr(m, "name")}
            has_param = "parametrize" in fn_marks
            if m_ast is not None and not m_b:
                if _eval_kleene_mark(m_ast, fn_marks, allow_unknown=has_param) is False:
                    return iter(())

            if not can_vectorize or not has_param:
                return orig_genfunctions(self, name, funcobj)

            if (
                inspect.iscoroutinefunction(funcobj)
                or inspect.isasyncgenfunction(funcobj)
                or inspect.isgeneratorfunction(funcobj)
                or hasattr(funcobj, "is_hypothesis_test")
            ):
                return orig_genfunctions(self, name, funcobj)
            if fn_marks & {"skip", "skipif", "xfail", "timeout", "usefixtures", "filterwarnings"}:
                return orig_genfunctions(self, name, funcobj)

            cls_obj = None
            if isinstance(self, Class):
                cls_obj = self.obj
                if any(hasattr(cls_obj, h) for h in ("setup_class", "teardown_class", "setup_method", "teardown_method", "setUp", "tearDown")):
                    return orig_genfunctions(self, name, funcobj)
            mod_p = self if isinstance(self, Module) else self.getparent(Module)
            if mod_p is not None and any(hasattr(mod_p.obj, h) for h in ("setup_module", "teardown_module", "setup_function", "teardown_function")):
                return orig_genfunctions(self, name, funcobj)

            if hasattr(fm, "_getautousenames") and any(True for _ in fm._getautousenames(self)):
                return orig_genfunctions(self, name, funcobj)

            p_marks = [m for m in self.iter_markers(name="parametrize")] + [
                m for m in reversed(rm) if getattr(m, "name", "") == "parametrize"
            ]
            if not p_marks:
                return orig_genfunctions(self, name, funcobj)

            axes_names: list[tuple[str, ...]] = []
            axes_vals: list[list[Any]] = []
            axis_multi: list[bool] = []
            seen_args: set[str] = set()
            bail_out = False
            for pm in p_marks:
                if pm.kwargs.get("indirect") or pm.kwargs.get("scope") or len(pm.args) < 2:
                    bail_out = True
                    break
                raw_an, raw_av = pm.args[0], pm.args[1]
                an_tuple = (
                    tuple(x.strip() for x in raw_an.split(",") if x.strip())
                    if isinstance(raw_an, str)
                    else tuple(raw_an)
                )
                if not an_tuple or any(a in seen_args for a in an_tuple):
                    bail_out = True
                    break
                seen_args.update(an_tuple)
                is_multi = len(an_tuple) > 1
                try:
                    av_list = raw_av if isinstance(raw_av, (list, tuple)) else list(raw_av)
                except Exception:
                    bail_out = True
                    break

                if not any(isinstance(v, ParameterSet) for v in av_list):
                    clean_vals = list(av_list)
                else:
                    clean_vals = []
                    for v in av_list:
                        if isinstance(v, ParameterSet):
                            if v.marks:
                                pm_names = {mk.name for mk in v.marks if hasattr(mk, "name")}
                                if m_ast is not None and _eval_kleene_mark(m_ast, fn_marks | pm_names, allow_unknown=False) is False:
                                    continue
                                bail_out = True
                                break
                            clean_vals.append(v.values if is_multi else v.values[0])
                        else:
                            clean_vals.append(v)
                    if bail_out:
                        break
                if not clean_vals:
                    return iter(())
                axes_names.append(an_tuple)
                axes_vals.append(clean_vals)
                axis_multi.append(is_multi)

            if bail_out:
                return orig_genfunctions(self, name, funcobj)

            co = funcobj.__code__
            if co.co_flags & (inspect.CO_VARARGS | inspect.CO_VARKEYWORDS):
                return orig_genfunctions(self, name, funcobj)
            total_pos_kw = co.co_argcount + co.co_kwonlyargcount
            varnames = co.co_varnames[:total_pos_kw]
            start_v = 1 if (cls_obj is not None and varnames and varnames[0] == "self") else 0
            req_params = varnames[start_v:]
            n_defaults = len(funcobj.__defaults__ or ())
            non_default_cutoff = len(co.co_varnames[:co.co_argcount]) - start_v - n_defaults
            kw_defaults = funcobj.__kwdefaults__ or {}

            for idx_p, pname in enumerate(req_params):
                if pname not in seen_args:
                    has_def = (idx_p >= non_default_cutoff and idx_p < (co.co_argcount - start_v)) or (pname in kw_defaults)
                    if pname in raw_fmap or not has_def:
                        bail_out = True
                        break
            if bail_out:
                return orig_genfunctions(self, name, funcobj)

            flat_argnames = tuple(a for grp in axes_names for a in grp)
            positional_exact = flat_argnames == tuple(req_params)
            inner_prod = 1
            for ax in axes_vals[1:]:
                inner_prod *= len(ax)
            outer_len = len(axes_vals[0])
            outer_step = max(1, target_slice // max(1, inner_prod))
            groups = []
            am_tup = tuple(axis_multi)
            an_arg = None if positional_exact else flat_argnames
            for o_lo in range(0, outer_len, outer_step):
                o_hi = min(outer_len, o_lo + outer_step)
                groups.append(
                    SymbolicParamAxisGroup.from_parent(
                        self,
                        name=f"{name}[sym_{o_lo}_{o_hi}]",
                        func_obj=funcobj,
                        cls_obj=cls_obj,
                        argnames=an_arg,
                        axes=axes_vals,
                        axis_multi=am_tup,
                        outer_lo=o_lo,
                        outer_hi=o_hi,
                        slice_cases=(o_hi - o_lo) * inner_prod,
                    )
                )
            return iter(groups)

        PyCollector._genfunctions = _symbolic_genfunctions
        cfg.hook.pytest_collection(session=sess)
    finally:
        if cfg is not None and detector_plugin is not None:
            try:
                cfg.pluginmanager.unregister(detector_plugin)
            except Exception:
                pass
        PyCollector._genfunctions = orig_genfunctions
        _py_mod.pytest_collect_file = orig_py_collect_file
        gc.enable()

    collect_ms = round((time.perf_counter() - t_col0) * 1000.0, 2)

    # Propagate single-phase C-extension ImportError so the caller can fall back to the fork backend.
    if subinterp_cext_errors:
        raise ImportError(subinterp_cext_errors[0])

    # Halt immediately on collection errors unless --continue-on-collection-errors is set.
    if sess.testsfailed and not cfg.getvalue("continue_on_collection_errors"):
        return {
            "collection_failed": True,
            "cfg": cfg,
            "sess": sess,
            "collect_ms": collect_ms,
        }

    # Re-audit hooks after collection so conftest-defined hooks are always observed.
    s_direct: list[tuple[Any, tuple[str, ...]]] = []
    t_direct: list[tuple[Any, tuple[str, ...]]] = []
    zero_arg_setup: list[Any] = []
    zero_arg_teardown: list[Any] = []
    hook_direct_ok = (not disable_direct_call) and (
        not any(has_any_custom_hook(hn) for hn in _DIRECT_CALL_BLOCKED_HOOKS)
    )
    has_custom_sessionfinish = has_any_custom_hook("pytest_sessionfinish")

    import unittest as _ut
    _base_setup_cls = getattr(_ut.TestCase.setUpClass, "__func__", None)
    _base_teardown_cls = getattr(_ut.TestCase.tearDownClass, "__func__", None)

    all_items = sess.items
    non_autouse_session: set[str] = set()
    autouse_custom_session = False
    has_autouse_pkg_fixture = False
    has_autouse_mod_fixture = False
    has_autouse_cls_fixture = False
    pkg_fixtures: set[str] = set()
    mod_fixtures: set[str] = set()
    cls_fixtures: set[str] = set()
    for fname, val in raw_fmap.items():
        fds = [fd for sub in val.values() for fd in sub] if isinstance(val, dict) else val
        for fd in fds:
            if fd.scope == "session":
                fmod = getattr(fd.func, "__module__", "") or ""
                if fname not in ("request", "pytestconfig", "record_testsuite_property", "tmp_path_factory", "tmpdir_factory") and not fmod.startswith("_pytest."):
                    if getattr(fd, "_autouse", False):
                        autouse_custom_session = True
                    else:
                        non_autouse_session.add(fname)
            elif fd.scope == "package":
                if getattr(fd, "_autouse", False):
                    has_autouse_pkg_fixture = True
                pkg_fixtures.add(fname)
            elif fd.scope == "module":
                if getattr(fd, "_autouse", False):
                    has_autouse_mod_fixture = True
                mod_fixtures.add(fname)
            elif fd.scope == "class":
                if getattr(fd, "_autouse", False):
                    has_autouse_cls_fixture = True
                cls_fixtures.add(fname)

    mod_stateful_cache: dict[Any, bool] = {}
    cls_stateful_cache: dict[Any, bool] = {}

    def _is_module_stateful(mod_node: Any) -> bool:
        if mod_node is None:
            return False
        res = mod_stateful_cache.get(mod_node)
        if res is not None:
            return res
        mobj = getattr(mod_node, "obj", None)
        stateful = has_autouse_mod_fixture or (
            mobj is not None
            and any(hasattr(mobj, h) for h in ("setup_module", "teardown_module", "setUpModule", "tearDownModule"))
        )
        mod_stateful_cache[mod_node] = stateful
        return stateful

    def _is_class_stateful(cls_node: Any) -> bool:
        if cls_node is None:
            return False
        res = cls_stateful_cache.get(cls_node)
        if res is not None:
            return res
        cobj = getattr(cls_node, "obj", None)
        stateful = has_autouse_cls_fixture
        if not stateful and cobj is not None:
            if any(hasattr(cobj, h) for h in ("setup_class", "teardown_class")):
                stateful = True
            else:
                sc = getattr(cobj, "setUpClass", None)
                tc = getattr(cobj, "tearDownClass", None)
                if sc is not None and getattr(sc, "__func__", sc) is not _base_setup_cls:
                    stateful = True
                if tc is not None and getattr(tc, "__func__", tc) is not _base_teardown_cls:
                    stateful = True
        cls_stateful_cache[cls_node] = stateful
        return stateful

    has_hypothesis = False
    used_custom_session_fixture = autouse_custom_session
    direct_single = [False] * len(all_items)
    sym_units: list[tuple[str, Any, int]] = []
    pinned_w0: list[int] = []
    stateful_buckets: dict[Any, list[int]] = {}
    stateless_cls_buckets: dict[Any, list[int]] = {}
    free_std: list[int] = []
    sym_cases_total = 0
    direct_single_total = 0

    for idx, it in enumerate(all_items):
        if isinstance(it, SymbolicParamAxisGroup):
            sym_cases_total += it.slice_cases
            sym_units.append(("sym", idx, it.slice_cases))
            continue

        fn = getattr(it, "obj", None)
        if fn is not None and hasattr(fn, "is_hypothesis_test"):
            has_hypothesis = True

        if hook_direct_ok and type(it) is Function and fn is not None:
            if not (
                inspect.iscoroutinefunction(fn)
                or inspect.isasyncgenfunction(fn)
                or inspect.isgeneratorfunction(fn)
                or hasattr(fn, "is_hypothesis_test")
            ):
                if not any(m.name in ("skip", "skipif", "xfail", "timeout", "usefixtures", "filterwarnings") for m in it.iter_markers()):
                    cls_p = it.getparent(Class)
                    c_ok = True
                    if cls_p is not None and any(hasattr(cls_p.obj, h) for h in ("setup_class", "teardown_class", "setup_method", "teardown_method", "setUp", "tearDown")):
                        c_ok = False
                    fi = getattr(it, "_fixtureinfo", None)
                    if c_ok and fi is not None:
                        cs = getattr(it, "callspec", None)
                        pkeys = set(cs.params.keys()) if cs else set()
                        if set(fi.names_closure).issubset(pkeys) and all(
                            fd.func.__name__ == "get_direct_param_fixture_func"
                            for k in fi.names_closure
                            for fd in fi.name2fixturedefs.get(k, ())
                        ):
                            direct_single[idx] = True
                            direct_single_total += 1

        fnames = set(getattr(it, "fixturenames", ()))
        cls_parent = it.getparent(Class)
        mod_parent = it.getparent(Module)
        if non_autouse_session and (fnames & non_autouse_session):
            used_custom_session_fixture = True
            pinned_w0.append(idx)
        elif has_autouse_pkg_fixture or (fnames & pkg_fixtures):
            scope_key = ("pkg", str(it.path.parent))
            stateful_buckets.setdefault(scope_key, []).append(idx)
        elif (fnames & mod_fixtures) or _is_module_stateful(mod_parent):
            scope_key = ("mod", str(it.path))
            stateful_buckets.setdefault(scope_key, []).append(idx)
        elif (fnames & cls_fixtures) or (cls_parent is not None and _is_class_stateful(cls_parent)):
            scope_key = ("cls", str(it.path), cls_parent.nodeid if cls_parent is not None else "")
            stateful_buckets.setdefault(scope_key, []).append(idx)
        elif cls_parent is not None:
            scope_key = ("free_cls", str(it.path), cls_parent.nodeid)
            stateless_cls_buckets.setdefault(scope_key, []).append(idx)
        else:
            free_std.append(idx)

    # Only pin session fixtures to worker 0 when a proper subset of items requests them.
    if pinned_w0 and len(pinned_w0) == len(all_items):
        free_std.extend(pinned_w0)
        pinned_w0 = []

    # Stateless class & dominant-module scope-safe tail-skew splitting.
    # When sharding (`shard_n > 1`) or seeding (`randomly_seed is not None`), keep
    # scope buckets and per-file buckets atomic so shards form an exact partition
    # independent of `n_workers` and locked files keep declaration order.
    root_real = os.path.realpath(str(root))
    shard_m = shard[0] if shard is not None else 1
    shard_n = shard[1] if shard is not None else 1
    w_eff = max(1, n_workers)
    std_total = sum(len(v) for v in stateful_buckets.values()) + sum(len(v) for v in stateless_cls_buckets.values()) + len(free_std)
    dominant_thresh = max(24, min(64, max(1, std_total // (3 * w_eff))))

    tagged_units: list[tuple[str, Any, bool]] = []
    if mutating_inline_snapshot:
        # Keep every test in a file on one worker so inline-snapshot write-backs never race.
        pinned_paths = {str(all_items[i].path) for i in pinned_w0}
        by_file: dict[str, list[int]] = {}
        new_pinned: list[int] = []
        for idx, it in enumerate(all_items):
            pstr = str(it.path)
            if pstr in pinned_paths:
                new_pinned.append(idx)
            else:
                by_file.setdefault(pstr, []).append(idx)
        pinned_w0 = new_pinned
        for _, f_idxs in by_file.items():
            tagged_units.append(("std", f_idxs, True))
    else:
        for _, idxs in stateful_buckets.items():
            tagged_units.append(("std", list(idxs), True))

        for _, idxs in stateless_cls_buckets.items():
            if shard_n == 1 and randomly_seed is None and w_eff > 1 and len(idxs) > dominant_thresh:
                csz = max(12, min(48, (len(idxs) + 2 * w_eff - 1) // (2 * w_eff)))
                for p_i in range(0, len(idxs), csz):
                    tagged_units.append(("std", idxs[p_i : p_i + csz], False))
            else:
                tagged_units.append(("std", list(idxs), False))

        free_by_file: dict[Any, list[int]] = {}
        for idx in free_std:
            free_by_file.setdefault(all_items[idx].path, []).append(idx)
        if shard_n > 1 or randomly_seed is not None or len(free_by_file) >= 2 * w_eff:
            for _, f_idxs in free_by_file.items():
                if shard_n == 1 and randomly_seed is None and w_eff > 1 and len(f_idxs) > dominant_thresh:
                    csz = max(16, min(64, (len(f_idxs) + 2 * w_eff - 1) // (2 * w_eff)))
                    for p_i in range(0, len(f_idxs), csz):
                        tagged_units.append(("std", f_idxs[p_i : p_i + csz], False))
                else:
                    tagged_units.append(("std", list(f_idxs), False))
        else:
            pos = 0
            rem_total = len(free_std)
            denom = 3 * w_eff
            while pos < rem_total:
                left = rem_total - pos
                csize = max(1, min(32, (left + denom - 1) // denom))
                tagged_units.append(("std", free_std[pos : pos + csize], False))
                pos += csize

        tagged_units.sort(key=lambda u: len(u[1]), reverse=True)
        for _, idx, _ in sorted(sym_units, key=lambda x: -x[2]):
            tagged_units.append(("sym", idx, False))

    if shard_n > 1:
        durations = _load_unit_durations(root)
        file_counts: dict[str, int] = {}
        for it in all_items:
            rel_it = _normalize_rel_posix(str(it.path), root_real)
            file_counts[rel_it] = file_counts.get(rel_it, 0) + 1

        def _weight_std(idxs: list[int]) -> float:
            w_val = 0.0
            for idx_i in idxs:
                rel_it = _normalize_rel_posix(str(all_items[idx_i].path), root_real)
                dur = durations.get(rel_it)
                if dur is not None and dur > 0.0:
                    w_val += dur / max(1, file_counts.get(rel_it, 1))
                else:
                    w_val += 1.0
            return w_val

        shard_groups: list[tuple[float, str, str, Any, bool]] = []
        if pinned_w0:
            p_gid = "pinned_w0:" + "|".join(sorted(all_items[i].nodeid for i in pinned_w0))
            shard_groups.append((_weight_std(pinned_w0), p_gid, "pinned_w0", pinned_w0, True))
        for ukind, upayload, is_sf in tagged_units:
            if ukind == "sym":
                vc = all_items[upayload]
                rel_vc = _normalize_rel_posix(str(vc.path), root_real)
                dur = durations.get(rel_vc)
                w_val = dur if (dur is not None and dur > 0.0) else float(max(1, vc.slice_cases))
                gid = "sym:" + vc.nodeid
            else:
                w_val = _weight_std(upayload)
                gid = "std:" + "|".join(sorted(all_items[i].nodeid for i in upayload))
            shard_groups.append((w_val, gid, ukind, upayload, is_sf))

        shard_groups.sort(key=lambda g: (-g[0], g[1]))
        loads: list[tuple[float, int]] = [(0.0, s_idx) for s_idx in range(shard_n)]
        heapq.heapify(loads)
        kept_units: list[tuple[str, Any, bool]] = []
        kept_pinned: list[int] = []
        for w_val, _gid, ukind, upayload, is_sf in shard_groups:
            cur_load, s_idx = heapq.heappop(loads)
            heapq.heappush(loads, (cur_load + w_val, s_idx))
            if s_idx == shard_m - 1:
                if ukind == "pinned_w0":
                    kept_pinned = list(upayload)
                else:
                    kept_units.append((ukind, upayload, is_sf))
        pinned_w0 = kept_pinned
        tagged_units = kept_units

    if randomly_seed is not None:
        rng = random.Random(randomly_seed)
        locked_set = {
            _normalize_rel_posix(p, root_real)
            for p in (stateful_order_locked_files or ())
        }
        shuffled_units: list[tuple[str, Any, bool]] = []
        for ukind, upayload, is_sf in tagged_units:
            if ukind == "std" and not is_sf:
                has_locked = any(
                    _normalize_rel_posix(str(all_items[i].path), root_real) in locked_set
                    for i in upayload
                )
                if not has_locked:
                    new_idxs = list(upayload)
                    rng.shuffle(new_idxs)
                    upayload = new_idxs
            shuffled_units.append((ukind, upayload, is_sf))
        rng.shuffle(shuffled_units)
        tagged_units = shuffled_units

    units: list[tuple[str, Any]] = [(ukind, upayload) for ukind, upayload, _ in tagged_units]

    can_reuse_subinterp_plan = (
        hook_direct_ok
        and not has_custom_sessionfinish
        and not mutating_inline_snapshot
        and not snapshot_update
        and not used_custom_session_fixture
        and not pinned_w0
        and shard_n == 1
        and randomly_seed is None
        and not disable_direct_call
    )

    return {
        "collection_failed": False,
        "cfg": cfg,
        "sess": sess,
        "parent_base": parent_base,
        "all_items": all_items,
        "units": units,
        "pinned_w0": pinned_w0,
        "direct_single": direct_single,
        "s_direct": s_direct,
        "t_direct": t_direct,
        "zero_arg_setup": zero_arg_setup,
        "zero_arg_teardown": zero_arg_teardown,
        "has_hypothesis": has_hypothesis,
        "has_custom_sessionfinish": has_custom_sessionfinish or mutating_inline_snapshot,
        "mutating_inline_snapshot": mutating_inline_snapshot,
        "can_reuse_subinterp_plan": can_reuse_subinterp_plan,
        "collect_ms": collect_ms,
        "collect_skipped": collect_skipped_box[0],
        "sym_cases": sym_cases_total,
        "direct_cases": sym_cases_total + direct_single_total,
        "SymbolicParamAxisGroup": SymbolicParamAxisGroup,
    }


def _run_symbolic_group(
    vc: Any,
    s_call: Any,
    t_call: Any,
    root_real: str = "",
    llm: bool = False,
    llm_full_tb: bool = False,
    capture_locals: bool = False,
) -> tuple[int, int, int, list[dict[str, Any]]]:
    from _pytest.outcomes import Skipped, XFailed

    fn = vc.func_obj
    c_cls = vc.cls_obj
    anames = vc.argnames
    axes = vc.axes
    am = vc.axis_multi
    ax0 = axes[0][vc.outer_lo : vc.outer_hi]
    n_axes = len(axes)
    passed = 0
    skipped = 0
    xfailed = 0
    fails: list[dict[str, Any]] = []

    def rec_fail(label: str, exc: BaseException) -> None:
        tb = exc.__traceback__
        if llm and not llm_full_tb and root_real:
            longrepr = _format_llm_traceback(type(exc), exc, tb, root_real)
        else:
            longrepr = "".join(traceback.format_exception(type(exc), exc, tb))
        entry: dict[str, Any] = {
            "node_id": f"{vc.parent.nodeid}::{fn.__name__}[{label}]",
            "duration_ms": 0.0,
            "longrepr": longrepr,
        }
        if capture_locals and root_real:
            entry["locals"] = _extract_tb_locals(tb, root_real)
        fails.append(entry)

    if anames is None and n_axes == 1:
        m0 = am[0]
        if c_cls is None and not m0:
            for v0 in ax0:
                try:
                    if s_call is not None:
                        s_call()
                    fn(v0)
                    passed += 1
                except Skipped:
                    skipped += 1
                except XFailed:
                    xfailed += 1
                except BaseException as exc:
                    rec_fail(repr(v0), exc)
                finally:
                    if t_call is not None:
                        t_call()
        elif c_cls is None and m0:
            for v0 in ax0:
                try:
                    if s_call is not None:
                        s_call()
                    fn(*v0)
                    passed += 1
                except Skipped:
                    skipped += 1
                except XFailed:
                    xfailed += 1
                except BaseException as exc:
                    rec_fail(repr(v0), exc)
                finally:
                    if t_call is not None:
                        t_call()
        elif c_cls is not None and not m0:
            for v0 in ax0:
                try:
                    if s_call is not None:
                        s_call()
                    fn(c_cls(), v0)
                    passed += 1
                except Skipped:
                    skipped += 1
                except XFailed:
                    xfailed += 1
                except BaseException as exc:
                    rec_fail(repr(v0), exc)
                finally:
                    if t_call is not None:
                        t_call()
        else:
            for v0 in ax0:
                try:
                    if s_call is not None:
                        s_call()
                    fn(c_cls(), *v0)
                    passed += 1
                except Skipped:
                    skipped += 1
                except XFailed:
                    xfailed += 1
                except BaseException as exc:
                    rec_fail(repr(v0), exc)
                finally:
                    if t_call is not None:
                        t_call()
    elif anames is None and n_axes == 2:
        ax1 = axes[1]
        m0, m1 = am[0], am[1]
        if c_cls is None and not m0 and not m1:
            for v0 in ax0:
                for v1 in ax1:
                    try:
                        if s_call is not None:
                            s_call()
                        fn(v0, v1)
                        passed += 1
                    except Skipped:
                        skipped += 1
                    except XFailed:
                        xfailed += 1
                    except BaseException as exc:
                        rec_fail(f"{v0!r}-{v1!r}", exc)
                    finally:
                        if t_call is not None:
                            t_call()
        elif c_cls is not None and not m0 and not m1:
            for v0 in ax0:
                for v1 in ax1:
                    try:
                        if s_call is not None:
                            s_call()
                        fn(c_cls(), v0, v1)
                        passed += 1
                    except Skipped:
                        skipped += 1
                    except XFailed:
                        xfailed += 1
                    except BaseException as exc:
                        rec_fail(f"{v0!r}-{v1!r}", exc)
                    finally:
                        if t_call is not None:
                            t_call()
        else:
            for v0 in ax0:
                t0_part = tuple(v0) if m0 else (v0,)
                for v1 in ax1:
                    args = t0_part + (tuple(v1) if m1 else (v1,))
                    try:
                        if s_call is not None:
                            s_call()
                        if c_cls is not None:
                            fn(c_cls(), *args)
                        else:
                            fn(*args)
                        passed += 1
                    except Skipped:
                        skipped += 1
                    except XFailed:
                        xfailed += 1
                    except BaseException as exc:
                        rec_fail(repr(args), exc)
                    finally:
                        if t_call is not None:
                            t_call()
    else:
        sub_axes = [ax0] + axes[1:]
        for prod in itertools.product(*sub_axes):
            flat: list[Any] = []
            for idx_a, val in enumerate(prod):
                if am[idx_a]:
                    flat.extend(val)
                else:
                    flat.append(val)
            try:
                if s_call is not None:
                    s_call()
                if anames is None:
                    if c_cls is not None:
                        fn(c_cls(), *flat)
                    else:
                        fn(*flat)
                else:
                    kw = dict(zip(anames, flat))
                    if c_cls is not None:
                        getattr(c_cls(), fn.__name__)(**kw)
                    else:
                        fn(**kw)
                passed += 1
            except Skipped:
                skipped += 1
            except XFailed:
                xfailed += 1
            except BaseException as exc:
                rec_fail(repr(flat), exc)
            finally:
                if t_call is not None:
                    t_call()

    return passed, skipped, xfailed, fails


def _execute_shard_in_current_subinterp(
    plan: dict[str, Any],
    root: Path,
    wid: int,
    work_q: Any,
    enable_cov: bool,
    finalize_session: bool = False,
    track_dyn_reach: bool = False,
    llm: bool = False,
    llm_full_tb: bool = False,
    capture_locals: bool = False,
    probes: list[str] | None = None,
    probe_vars: list[str] | None = None,
    max_hits: int = 1,
    on_exception: Any = None,
    snapshot_update: bool = False,
) -> dict[str, Any]:
    """Runs inside a `PEP 734` sub-interpreter (or `inproc-serial` / `--dap`) with isolated
    `sys.monitoring` tool slots (`DEBUGGER=0`, `PROBE=3`, `COV=4`)."""
    from _pytest.outcomes import Skipped, XFailed
    from _pytest.python import Class

    snap_mod = None
    if snapshot_update:
        import ryjin.snapshot  # noqa: F401
        _rsnap = sys.modules["ryjin.snapshot"]
        _rsnap._reset_update_mode(True)
        snap_mod = _rsnap

    t0 = time.perf_counter()
    root_real = os.path.realpath(str(root))
    cfg = plan["cfg"]
    sess = plan["sess"]
    parent_base = plan["parent_base"]
    all_items = plan["all_items"]
    units = plan["units"]
    n_units = len(units)
    pinned_w0 = plan["pinned_w0"]
    direct_single = plan["direct_single"]
    s_direct = plan["s_direct"]
    t_direct = plan["t_direct"]
    z_s = plan["zero_arg_setup"]
    z_t = plan["zero_arg_teardown"]

    if parent_base is not None and hasattr(cfg, "_tmp_path_factory"):
        wbase = parent_base / f"gw{wid}"
        wbase.mkdir(parents=True, exist_ok=True)
        cfg._tmp_path_factory._basetemp = wbase
        if hasattr(cfg, "_tmpdirhandler"):
            cfg._tmpdirhandler._basetemp = wbase

    import warnings as _w
    with _w.catch_warnings():
        _w.simplefilter("ignore", DeprecationWarning)
        asyncio.set_event_loop(None)

    s_call = None if not z_s else (z_s[0] if len(z_s) == 1 else (lambda: [f() for f in z_s]))
    t_call = None if not z_t else (z_t[0] if len(z_t) == 1 else (lambda: [f() for f in z_t]))

    probe_mgr: _RyjinProbeManager | None = None
    if probes:
        probe_specs = _parse_probe_specs(probes, root)
        if probe_specs:
            probe_mgr = _RyjinProbeManager(root_real, probe_specs, probe_vars, max_hits)
            probe_mgr.install()

    mon = getattr(sys, "monitoring", None)
    cov_hits: dict[str, set[int]] = {}
    dyn_reach: dict[str, set[str]] = {}
    file_durations_ms: dict[str, float] = {}
    active_test_rel = [""]
    fn_rel_cache: dict[str, str] = {}
    prefix = root_real if root_real.endswith(os.sep) else root_real + os.sep
    cov_active = False

    def _cov_rel(fn: str) -> str:
        cached = fn_rel_cache.get(fn)
        if cached is not None:
            return cached
        if not fn or fn.startswith("<"):
            fn_rel_cache[fn] = ""
            return ""
        real = os.path.realpath(fn)
        if real == _HOST_FILE_REAL or not real.startswith(prefix):
            fn_rel_cache[fn] = ""
            return ""
        rel = real[len(prefix) :].replace("\\", "/")
        if _is_excluded_rel_parts(rel):
            fn_rel_cache[fn] = ""
            return ""
        fn_rel_cache[fn] = rel
        return rel

    if enable_cov and mon is not None:
        try:
            disable = mon.DISABLE
            mon.restart_events()
            mon.use_tool_id(COVERAGE_TOOL_ID, "ryjin_pep734_cov")

            def on_line(code: Any, line: int) -> Any:
                rel = _cov_rel(code.co_filename)
                if rel:
                    s = cov_hits.get(rel)
                    if s is None:
                        s = set()
                        cov_hits[rel] = s
                    s.add(line)
                    if track_dyn_reach and active_test_rel[0] and not _is_test_rel_path(rel):
                        dyn_reach.setdefault(rel, set()).add(active_test_rel[0])
                return disable

            mon.register_callback(COVERAGE_TOOL_ID, mon.events.LINE, on_line)
            mon.set_events(COVERAGE_TOOL_ID, mon.events.LINE)
            cov_active = True
        except Exception:
            cov_active = False

    counts = [0, int(plan.get("collect_skipped", 0)) if wid == 0 else 0, 0]
    failures: list[dict[str, Any]] = []
    pending_fail_refs: dict[tuple[str, str], dict[str, Any]] = {}

    def _build_fail_entry(report: Any, prefix_txt: str = "") -> dict[str, Any]:
        raw_txt = getattr(report, "longreprtext", None) or str(report.longrepr)
        if prefix_txt:
            raw_txt = f"{prefix_txt}{raw_txt}"
        msg = _format_llm_longrepr_text(raw_txt, root_real) if (llm and not llm_full_tb) else raw_txt
        entry: dict[str, Any] = {
            "node_id": report.nodeid,
            "duration_ms": round(getattr(report, "duration", 0.0) * 1000.0, 2),
            "longrepr": msg,
        }
        if capture_locals:
            entry["locals"] = None
        pending_fail_refs[(report.nodeid, getattr(report, "when", "call"))] = entry
        return entry

    class Rec:
        def pytest_runtest_logreport(self, report: Any) -> None:
            if type(report).__name__ == "SubtestReport":
                if report.failed:
                    failures.append(_build_fail_entry(report))
                elif report.skipped:
                    counts[1] += 1
                return
            if report.when == "call":
                if report.outcome == "passed":
                    counts[0] += 1
                elif report.outcome == "skipped":
                    counts[1] += 1
                elif report.outcome == "xfailed":
                    counts[2] += 1
                else:
                    failures.append(_build_fail_entry(report))
            elif report.when == "setup" and report.skipped:
                counts[1] += 1
            elif report.failed:
                failures.append(_build_fail_entry(report, prefix_txt=f"error_{report.when}: "))

        def pytest_exception_interact(self, node: Any, call: Any, report: Any) -> None:
            if on_exception is not None and report.failed:
                try:
                    on_exception(node, call, report)
                except Exception:
                    pass
            if not report.failed or getattr(call, "excinfo", None) is None:
                return
            if not (capture_locals or (llm and not llm_full_tb)):
                return
            excinfo = call.excinfo
            exc_type = excinfo.type
            exc_val = excinfo.value
            tb = getattr(exc_val, "__traceback__", None)
            if not isinstance(tb, types.TracebackType):
                raw_tb = getattr(excinfo, "tb", None)
                tb = raw_tb if isinstance(raw_tb, types.TracebackType) else None
            key = (report.nodeid, getattr(report, "when", "call"))
            entry = pending_fail_refs.pop(key, None) or pending_fail_refs.pop(
                (getattr(node, "nodeid", report.nodeid), getattr(report, "when", "call")),
                None,
            )
            if entry is not None and tb is not None:
                if llm and not llm_full_tb:
                    entry["longrepr"] = _format_llm_traceback(exc_type, exc_val, tb, root_real)
                if capture_locals:
                    entry["locals"] = _extract_tb_locals(tb, root_real)
            tb = None
            exc_val = None

    rec = Rec()
    cfg.pluginmanager.register(rec, f"ryjin_sub_rec_{wid}")
    devnull_out = io.StringIO()
    devnull_err = io.StringIO()
    orig_out, orig_err = sys.stdout, sys.stderr
    sys.stdout, sys.stderr = devnull_out, devnull_err
    update_env_test = enable_cov or track_dyn_reach

    def run_std_indices(indices: list[int], next_after_unit: Any = None) -> None:
        for pos_i, k in enumerate(indices):
            it = all_items[k]
            rel_it = _normalize_rel_posix(str(it.path), root_real)
            active_test_rel[0] = rel_it
            if update_env_test:
                os.environ["RYJIN_ACTIVE_TEST_FILE"] = rel_it
            t_it0 = time.perf_counter()
            try:
                if direct_single[k]:
                    if sess._setupstate.stack:
                        sess._setupstate.teardown_exact(sess)
                    params = it.callspec.params if hasattr(it, "callspec") else {}
                    cls_p = it.getparent(Class)
                    nxt = all_items[indices[pos_i + 1]] if pos_i + 1 < len(indices) else next_after_unit
                    try:
                        for sfn, sargs in s_direct:
                            sfn(item=it) if "item" in sargs else sfn()
                        if cls_p is not None:
                            getattr(cls_p.obj(), it.originalname)(**params)
                        else:
                            it.obj(**params)
                        counts[0] += 1
                    except Skipped:
                        counts[1] += 1
                    except XFailed:
                        counts[2] += 1
                    except BaseException as exc:
                        tb = exc.__traceback__
                        msg = (
                            _format_llm_traceback(type(exc), exc, tb, root_real)
                            if (llm and not llm_full_tb)
                            else "".join(traceback.format_exception(type(exc), exc, tb))
                        )
                        fail_entry: dict[str, Any] = {
                            "node_id": it.nodeid,
                            "duration_ms": round((time.perf_counter() - t_it0) * 1000.0, 2),
                            "longrepr": msg,
                        }
                        if capture_locals:
                            fail_entry["locals"] = _extract_tb_locals(tb, root_real)
                        failures.append(fail_entry)
                    finally:
                        for tfn, targs in t_direct:
                            kw = {}
                            if "item" in targs:
                                kw["item"] = it
                            if "nextitem" in targs:
                                kw["nextitem"] = nxt
                            tfn(**kw) if kw else tfn()
                else:
                    nxt_idx = indices[pos_i + 1] if pos_i + 1 < len(indices) else None
                    if nxt_idx is not None:
                        nxt = sess if direct_single[nxt_idx] else all_items[nxt_idx]
                    else:
                        nxt = next_after_unit
                    cfg.hook.pytest_runtest_protocol(item=it, nextitem=nxt)
            finally:
                dt_ms = (time.perf_counter() - t_it0) * 1000.0
                file_durations_ms[rel_it] = file_durations_ms.get(rel_it, 0.0) + dt_ms

    def _next_after_unit(next_u_idx: int) -> Any:
        if next_u_idx < 0 or next_u_idx >= n_units:
            return None
        nkind, npayload = units[next_u_idx]
        if nkind == "sym" or not npayload:
            return sess
        first_idx = npayload[0]
        return sess if direct_single[first_idx] else all_items[first_idx]

    try:
        pending_u_idx: int | None = None
        if wid == 0 and pinned_w0:
            pending_u_idx = work_q.get()
            run_std_indices(pinned_w0, _next_after_unit(pending_u_idx))

        if pending_u_idx is None:
            curr_u_idx = work_q.get()
        else:
            curr_u_idx = pending_u_idx

        while curr_u_idx >= 0:
            next_u_idx = work_q.get()
            if curr_u_idx < n_units:
                ukind, upayload = units[curr_u_idx]
                if ukind == "sym":
                    if sess._setupstate.stack:
                        sess._setupstate.teardown_exact(sess)
                    vc = all_items[upayload]
                    rel_vc = _normalize_rel_posix(str(vc.path), root_real)
                    active_test_rel[0] = rel_vc
                    if update_env_test:
                        os.environ["RYJIN_ACTIVE_TEST_FILE"] = rel_vc
                    t_sym0 = time.perf_counter()
                    p_a, s_a, x_a, f_a = _run_symbolic_group(
                        vc,
                        s_call,
                        t_call,
                        root_real=root_real,
                        llm=llm,
                        llm_full_tb=llm_full_tb,
                        capture_locals=capture_locals,
                    )
                    file_durations_ms[rel_vc] = file_durations_ms.get(rel_vc, 0.0) + (
                        (time.perf_counter() - t_sym0) * 1000.0
                    )
                    counts[0] += p_a
                    counts[1] += s_a
                    counts[2] += x_a
                    if f_a:
                        failures.extend(f_a)
                else:
                    run_std_indices(upayload, _next_after_unit(next_u_idx))
                if devnull_out.tell():
                    devnull_out.seek(0)
                    devnull_out.truncate(0)
                if devnull_err.tell():
                    devnull_err.seek(0)
                    devnull_err.truncate(0)
            curr_u_idx = next_u_idx

        sess._setupstate.teardown_exact(None)
    finally:
        active_test_rel[0] = ""
        sys.stdout, sys.stderr = orig_out, orig_err
        cfg.pluginmanager.unregister(rec)
        if probe_mgr is not None:
            collected_probes = probe_mgr.results()
            probe_mgr.uninstall()
        else:
            collected_probes = []
        if cov_active and mon is not None:
            try:
                mon.set_events(COVERAGE_TOOL_ID, 0)
                mon.register_callback(COVERAGE_TOOL_ID, mon.events.LINE, None)
                mon.free_tool_id(COVERAGE_TOOL_ID)
            except Exception:
                pass
        if finalize_session:
            cfg.hook.pytest_sessionfinish(session=sess, exitstatus=1 if failures else 0)
            cfg._ensure_unconfigure()

    snapshot_updates = snap_mod._drain_records() if snap_mod is not None else []
    if snap_mod is not None:
        snap_mod._set_update_mode(False)

    return {
        "ms": round((time.perf_counter() - t0) * 1000.0, 2),
        "passed": counts[0],
        "skipped": counts[1] + counts[2],
        "failures": failures,
        "cov": cov_hits if enable_cov else {},
        "dyn_reach": dyn_reach if track_dyn_reach else {},
        "file_durations_ms": file_durations_ms,
        "probes": collected_probes,
        "snapshot_updates": snapshot_updates,
    }


_SUBINTERP_BOOT_SNIPPET = """
import gc, json, os, pathlib, sys, traceback
gc.freeze = lambda: None
os.environ["PYTEST_DISABLE_PLUGIN_AUTOLOAD"] = "1"
sys.path[:] = list(_ryjin_sys_path)
import zygote_host as _zh

_RYJIN_ROOT = pathlib.Path(_ryjin_root_str).resolve()
try:
    _RYJIN_PLAN = _zh._build_session_and_plan(
        root=_RYJIN_ROOT,
        targets=list(_ryjin_targets),
        keyword=_ryjin_keyword,
        markexpr=_ryjin_markexpr,
        zero_assert_files=list(_ryjin_zero_assert),
        n_workers=int(_ryjin_workers),
        in_subinterpreter=True,
        ignores=list(_ryjin_ignores),
        override_ini=list(_ryjin_override_ini),
        warnings_filters=list(_ryjin_warnings),
        shard=tuple(_ryjin_shard) if _ryjin_shard is not None else None,
        randomly_seed=_ryjin_randomly_seed,
        stateful_order_locked_files=list(_ryjin_locked_files),
        benchmark_disable=bool(_ryjin_bench_disable),
        benchmark_skip=bool(_ryjin_bench_skip),
        benchmark_only=bool(_ryjin_bench_only),
        disable_direct_call=bool(_ryjin_disable_direct_call),
        inline_snapshot_mode=_ryjin_inline_snapshot_mode,
        has_empty_snapshot_call=bool(_ryjin_has_empty_snapshot_call),
        uses_inline_snapshot=bool(_ryjin_uses_inline_snapshot),
        snapshot_update=bool(_ryjin_snapshot_update),
    )
    if _RYJIN_PLAN["collection_failed"]:
        _cfg = _RYJIN_PLAN["cfg"]
        _sess = _RYJIN_PLAN["sess"]
        _tr = _cfg.pluginmanager.get_plugin("terminalreporter")
        if _tr is not None:
            _cfg.pluginmanager.unregister(_tr)
        _ryjin_boot_q.put(json.dumps({
            "wid": int(_ryjin_wid),
            "ok": True,
            "collection_failed": True,
            "collect_ms": _RYJIN_PLAN["collect_ms"],
        }))
    else:
        _tr = _RYJIN_PLAN["cfg"].pluginmanager.get_plugin("terminalreporter")
        if _tr is not None:
            _RYJIN_PLAN["cfg"].pluginmanager.unregister(_tr)
        _ryjin_boot_q.put(json.dumps({
            "wid": int(_ryjin_wid),
            "ok": True,
            "collection_failed": False,
            "collect_ms": _RYJIN_PLAN["collect_ms"],
            "n_units": len(_RYJIN_PLAN["units"]),
            "has_pinned_w0": bool(_RYJIN_PLAN["pinned_w0"]),
            "has_custom_sessionfinish": bool(_RYJIN_PLAN["has_custom_sessionfinish"]),
            "can_reuse": bool(_RYJIN_PLAN["can_reuse_subinterp_plan"]),
            "sym_cases": _RYJIN_PLAN["sym_cases"],
            "direct_cases": _RYJIN_PLAN["direct_cases"],
        }))
except BaseException as _exc:
    _ryjin_boot_q.put(json.dumps({
        "wid": int(_ryjin_wid),
        "ok": False,
        "exc_type": type(_exc).__name__,
        "error": f"{_exc}\\n{traceback.format_exc()}",
    }))
"""

_SUBINTERP_RUN_SNIPPET = """
import pickle as _pkl
import zygote_host as _zh
# Never run `_ensure_unconfigure()` concurrently across 3.14t sub-interpreter threads.
_res = _zh._execute_shard_in_current_subinterp(
    plan=_RYJIN_PLAN,
    root=_RYJIN_ROOT,
    wid=int(_ryjin_wid),
    work_q=_ryjin_work_q,
    enable_cov=bool(_ryjin_use_cov),
    finalize_session=False,
    track_dyn_reach=bool(_ryjin_track_dyn_reach),
    llm=bool(_ryjin_llm),
    llm_full_tb=bool(_ryjin_llm_full_tb),
    capture_locals=bool(_ryjin_locals),
    probes=list(_ryjin_probes),
    probe_vars=list(_ryjin_probe_vars),
    max_hits=int(_ryjin_max_hits),
    snapshot_update=bool(_ryjin_snapshot_update),
)
_ryjin_last_failed = len(_res["failures"])
_ryjin_res_q.put(_pkl.dumps(_res, protocol=5))
"""

_SUBINTERP_FINALIZE_SNIPPET = """
import json
try:
    _cfg = _RYJIN_PLAN["cfg"]
    _sess = _RYJIN_PLAN["sess"]
    _cfg.hook.pytest_sessionfinish(session=_sess, exitstatus=1 if _ryjin_last_failed else 0)
    _cfg._ensure_unconfigure()
    _ryjin_fin_q.put(json.dumps({"ok": True}))
except BaseException as _exc:
    _ryjin_fin_q.put(json.dumps({"ok": False, "error": str(_exc)}))
"""


def _prewarm_main_cext_imports() -> None:
    """Ensure core C-extensions and pytest core are dlopen'd once in main interpreter
    before parallel sub-interpreter boot so concurrent sub-interpreter imports never race on dlopen."""
    for mod in ("pytest", "_pytest.config", "zlib", "pyexpat", "unicodedata", "_json", "_blake2"):
        try:
            __import__(mod)
        except Exception:
            pass


class SubInterpreterPlanPool:
    """Manages `W` isolated PEP 734 sub-interpreters inside 1 OS process (0 `os.fork()`, all-OS)."""

    def __init__(
        self,
        root: Path,
        interps: list[Any],
        collect_ms: float,
        n_units: int,
        has_pinned_w0: bool,
        has_custom_sessionfinish: bool,
        can_reuse: bool,
        sym_cases: int,
        direct_cases: int,
    ) -> None:
        self.root = root
        self.root_real = os.path.realpath(str(root))
        self.interps = interps
        self.collect_ms = collect_ms
        self.n_units = n_units
        self.has_pinned_w0 = has_pinned_w0
        self.has_custom_sessionfinish = has_custom_sessionfinish
        self.can_reuse = can_reuse
        self.sym_cases = sym_cases
        self.direct_cases = direct_cases
        self.closed = False

    @classmethod
    def create_and_boot(
        cls,
        root: Path,
        targets: list[str],
        keyword: str | None,
        markexpr: str | None,
        zero_assert_files: list[str],
        n_workers: int,
        ignores: list[str] | None = None,
        override_ini: list[str] | None = None,
        warnings_filters: list[str] | None = None,
        shard: tuple[int, int] | None = None,
        randomly_seed: int | None = None,
        stateful_order_locked_files: list[str] | None = None,
        benchmark_disable: bool = False,
        benchmark_skip: bool = False,
        benchmark_only: bool = False,
        disable_direct_call: bool = False,
        inline_snapshot_mode: str | None = None,
        has_empty_snapshot_call: bool = False,
        uses_inline_snapshot: bool = False,
        snapshot_update: bool = False,
    ) -> tuple[SubInterpreterPlanPool | None, dict[str, Any] | None, str | None]:
        """Creates and boots `PEP 734` sub-interpreters with serialized `i0` initialization.
        Returns `(pool, collection_error_response, fallback_reason)`."""
        if _pep734_ci is None:
            return None, None, "concurrent.interpreters unavailable"

        t_boot0 = time.perf_counter()
        _configure_sys_path(root)
        _prewarm_main_cext_imports()

        host_dir = str(Path(__file__).resolve().parent)
        base_paths = [p for p in sys.path if isinstance(p, str) and p != host_dir]
        forwarded_sys_path = tuple([*base_paths, host_dir])
        boot_q = _pep734_ci.create_queue()
        target_workers = max(1, n_workers)
        interps: list[Any] = []
        common_boot_kw: dict[str, Any] = {
            "_ryjin_sys_path": forwarded_sys_path,
            "_ryjin_root_str": str(root),
            "_ryjin_targets": tuple(targets),
            "_ryjin_keyword": keyword,
            "_ryjin_markexpr": markexpr,
            "_ryjin_zero_assert": tuple(zero_assert_files),
            "_ryjin_workers": target_workers,
            "_ryjin_ignores": tuple(ignores or ()),
            "_ryjin_override_ini": tuple(override_ini or ()),
            "_ryjin_warnings": tuple(warnings_filters or ()),
            "_ryjin_shard": tuple(shard) if shard is not None else None,
            "_ryjin_randomly_seed": randomly_seed,
            "_ryjin_locked_files": tuple(stateful_order_locked_files or ()),
            "_ryjin_bench_disable": benchmark_disable,
            "_ryjin_bench_skip": benchmark_skip,
            "_ryjin_bench_only": benchmark_only,
            "_ryjin_disable_direct_call": disable_direct_call,
            "_ryjin_inline_snapshot_mode": inline_snapshot_mode,
            "_ryjin_has_empty_snapshot_call": has_empty_snapshot_call,
            "_ryjin_uses_inline_snapshot": uses_inline_snapshot,
            "_ryjin_snapshot_update": snapshot_update,
            "_ryjin_boot_q": boot_q,
        }

        try:
            # Serialize initial sub-interpreter imports (`i0` before `i1..i_{W-1}`).
            i0 = _create_pep734_subinterpreter()
            interps.append(i0)
            i0.prepare_main(_ryjin_wid=0, **common_boot_kw)
            i0.exec(_SUBINTERP_BOOT_SNIPPET)
            meta0 = json.loads(boot_q.get())
            if not meta0.get("ok", False):
                for it in interps:
                    try:
                        it.close()
                    except Exception:
                        pass
                return None, None, f"{meta0.get('exc_type')}: {meta0.get('error')}"
            if meta0.get("collection_failed", False):
                for it in interps:
                    try:
                        it.close()
                    except Exception:
                        pass
                return None, {
                    "ok": True,
                    "collection_error": True,
                    "backend_used": "pep734-subinterp",
                    "workers_used": 1,
                    "passed": 0,
                    "failed": 1,
                    "skipped": 0,
                    "failures": [{
                        "node_id": "<collection>",
                        "duration_ms": meta0["collect_ms"],
                        "longrepr": "Interrupted: errors during collection",
                    }],
                    "probes": [],
                    "cov_files_hit": 0,
                    "cov_lines_hit": 0,
                    "cov_file_lines": {},
                    "dyn_reach": {},
                    "file_durations_ms": {},
                    "collect_ms": meta0["collect_ms"],
                    "exec_ms": 0.0,
                    "sym_cases": 0,
                    "direct_cases": 0,
                }, None

            n_units = int(meta0["n_units"])
            has_pinned_w0 = bool(meta0["has_pinned_w0"])
            needed_workers = max(1, min(target_workers, max(1, n_units + (1 if has_pinned_w0 else 0))))
            for wid in range(1, needed_workers):
                iw = _create_pep734_subinterpreter()
                interps.append(iw)
                iw.prepare_main(_ryjin_wid=wid, **common_boot_kw)
                iw.exec(_SUBINTERP_BOOT_SNIPPET)
                metaw = json.loads(boot_q.get())
                if not metaw.get("ok", False):
                    for it in interps:
                        try:
                            it.close()
                        except Exception:
                            pass
                    return None, None, f"{metaw.get('exc_type')}: {metaw.get('error')}"

            boot_ms = round((time.perf_counter() - t_boot0) * 1000.0, 2)
            pool = cls(
                root=root,
                interps=interps,
                collect_ms=boot_ms,
                n_units=n_units,
                has_pinned_w0=has_pinned_w0,
                has_custom_sessionfinish=bool(meta0.get("has_custom_sessionfinish", False)),
                can_reuse=bool(meta0["can_reuse"]),
                sym_cases=int(meta0["sym_cases"]),
                direct_cases=int(meta0["direct_cases"]),
            )
            return pool, None, None
        except BaseException as exc:
            for it in interps:
                try:
                    it.close()
                except Exception:
                    pass
            return None, None, f"{type(exc).__name__}: {exc}"

    def execute(
        self,
        enable_cov: bool,
        finalize_and_close: bool,
        process_exiting: bool = False,
        timeout_sec: float | None = None,
        track_dyn_reach: bool = False,
        llm: bool = False,
        llm_full_tb: bool = False,
        capture_locals: bool = False,
        probes: list[str] | None = None,
        probe_vars: list[str] | None = None,
        max_hits: int = 1,
        snapshot_update: bool = False,
    ) -> dict[str, Any]:
        assert _pep734_ci is not None
        active_interps = list(self.interps)
        n_active = len(active_interps)

        if self.n_units == 0 and not self.has_pinned_w0:
            if finalize_and_close and not process_exiting:
                self.close()
            return {
                "ok": True,
                "backend_used": "pep734-subinterp",
                "workers_used": 1,
                "passed": 0,
                "failed": 0,
                "skipped": 0,
                "failures": [],
                "probes": [],
                "cov_files_hit": 0,
                "cov_lines_hit": 0,
                "cov_file_lines": {},
                "dyn_reach": {},
                "file_durations_ms": {},
                "collect_ms": self.collect_ms,
                "exec_ms": 0.0,
                "sym_cases": 0,
                "direct_cases": 0,
            }

        t_exec0 = time.perf_counter()
        work_q = _pep734_ci.create_queue()
        res_q = _pep734_ci.create_queue()
        for idx in range(self.n_units):
            work_q.put(idx)
        for _ in range(n_active):
            work_q.put(-1)

        worker_errors: list[str] = []
        merged_cov: dict[str, set[int]] = {}
        merged_dyn_reach: dict[str, set[str]] = {}
        merged_durations: dict[str, float] = {}
        all_probes: list[dict[str, Any]] = []
        all_snapshot_updates: list[dict[str, Any]] = []
        tot_pass = 0
        tot_skip = 0
        all_failures: list[dict[str, Any]] = []

        spool_env = _SubprocessSpoolEnv(
            self.root_real,
            enable_cov=enable_cov,
            active=(enable_cov or track_dyn_reach),
        )
        with spool_env:
            def _drive(interp: Any, wid: int) -> None:
                try:
                    interp.prepare_main(
                        _ryjin_wid=wid,
                        _ryjin_work_q=work_q,
                        _ryjin_res_q=res_q,
                        _ryjin_use_cov=enable_cov,
                        _ryjin_track_dyn_reach=track_dyn_reach,
                        _ryjin_llm=llm,
                        _ryjin_llm_full_tb=llm_full_tb,
                        _ryjin_locals=capture_locals,
                        _ryjin_probes=tuple(probes or ()),
                        _ryjin_probe_vars=tuple(probe_vars or ()),
                        _ryjin_max_hits=int(max_hits),
                        _ryjin_snapshot_update=bool(snapshot_update),
                    )
                    interp.exec(_SUBINTERP_RUN_SNIPPET)
                except BaseException as exc:
                    worker_errors.append(f"subinterp[{wid}] failed: {exc}\n{traceback.format_exc()}")

            threads = [
                threading.Thread(target=_drive, args=(interp, wid), daemon=True)
                for wid, interp in enumerate(active_interps)
            ]
            for t in threads:
                t.start()

            if timeout_sec is not None:
                deadline = time.monotonic() + max(0.0, timeout_sec)
                for t in threads:
                    rem = deadline - time.monotonic()
                    if rem > 0.0:
                        t.join(timeout=rem)
                if any(t.is_alive() for t in threads):
                    return _make_timeout_response(
                        backend_label="pep734-subinterp",
                        actual_workers=n_active,
                        timeout_sec=timeout_sec,
                        collect_ms=self.collect_ms,
                        t_exec0=t_exec0,
                        sym_cases=self.sym_cases,
                        direct_cases=self.direct_cases,
                        force_daemon_exit=True,
                    )
            else:
                for t in threads:
                    t.join()

            if worker_errors:
                if finalize_and_close and not process_exiting:
                    self.close()
                raise RuntimeError("\n".join(worker_errors))

            for _ in range(n_active):
                part = pickle.loads(res_q.get())
                tot_pass += int(part["passed"])
                tot_skip += int(part["skipped"])
                all_failures.extend(part["failures"])
                for fn, lines in part["cov"].items():
                    merged_cov.setdefault(fn, set()).update(lines)
                for mod_rel, tset in (part.get("dyn_reach") or {}).items():
                    merged_dyn_reach.setdefault(mod_rel, set()).update(tset)
                for frel, ms in (part.get("file_durations_ms") or {}).items():
                    merged_durations[frel] = merged_durations.get(frel, 0.0) + float(ms)
                all_probes.extend(part.get("probes") or ())
                all_snapshot_updates.extend(part.get("snapshot_updates") or ())

            # Run custom `pytest_sessionfinish` hooks sequentially after worker threads join.
            if finalize_and_close and self.has_custom_sessionfinish:
                fin_q = _pep734_ci.create_queue()
                for iw in active_interps:
                    iw.prepare_main(_ryjin_fin_q=fin_q)
                    iw.exec(_SUBINTERP_FINALIZE_SNIPPET)
                    fmeta = json.loads(fin_q.get())
                    if not fmeta.get("ok", True):
                        all_failures.append({
                            "node_id": "<sessionfinish>",
                            "duration_ms": 0.0,
                            "longrepr": fmeta.get("error", "pytest_sessionfinish failed"),
                        })

            spool_env.merge_into(merged_cov, merged_dyn_reach)

        if finalize_and_close and not process_exiting:
            self.close()

        cov_file_lines = _normalize_cov_hits(merged_cov, self.root_real) if enable_cov else {}
        dyn_reach_out = _normalize_dyn_reach(merged_dyn_reach)
        probes_out = _finalize_probes(all_probes, max_hits)
        durations_out = {k: round(v, 2) for k, v in sorted(merged_durations.items())}
        exec_ms = round((time.perf_counter() - t_exec0) * 1000.0, 2)
        return {
            "ok": True,
            "backend_used": "pep734-subinterp",
            "workers_used": n_active,
            "passed": tot_pass,
            "failed": len(all_failures),
            "skipped": tot_skip,
            "failures": all_failures,
            "probes": probes_out,
            "snapshot_updates": all_snapshot_updates,
            "cov_files_hit": len(cov_file_lines),
            "cov_lines_hit": sum(len(v) for v in cov_file_lines.values()),
            "cov_file_lines": cov_file_lines,
            "dyn_reach": dyn_reach_out,
            "file_durations_ms": durations_out,
            "collect_ms": self.collect_ms,
            "exec_ms": exec_ms,
            "sym_cases": self.sym_cases,
            "direct_cases": self.direct_cases,
        }

    def close(self) -> None:
        if self.closed:
            return
        self.closed = True
        for it in self.interps:
            try:
                it.close()
            except Exception:
                pass
        self.interps.clear()


def _should_attempt_pep734(requested_backend: str) -> bool:
    """Use the sub-interpreter backend on Python 3.14+ unless `fork` or `spawn` is requested."""
    if requested_backend in ("fork", "fork-heki", "spawn"):
        return False
    return _pep734_ci is not None and sys.version_info >= (3, 14)


def _needs_spawn_backend(requested_backend: str) -> bool:
    """Use isolated spawned subprocess workers when requested or when `os.fork` is unsafe/absent."""
    if requested_backend == "spawn":
        return True
    return not hasattr(os, "fork") or fcntl is None or _process_threads_count() > 1


def _process_threads_count() -> int:
    """Return active OS thread count before calling `os.fork()`."""
    count = max(1, threading.active_count())
    try:
        with open("/proc/self/status", encoding="utf-8") as f:
            for line in f:
                if line.startswith("Threads:"):
                    count = max(count, int(line.split()[1]))
                    break
    except OSError:
        pass
    return count


def _execute_plan_spawned(
    root: Path,
    plan: dict[str, Any],
    opts: dict[str, Any],
    backend_label: str = "spawn",
) -> dict[str, Any]:
    """Execute a collected plan across isolated spawned Python worker subprocesses."""
    t_exec0 = time.perf_counter()
    root_real = os.path.realpath(str(root))
    if plan["collection_failed"]:
        cfg = plan["cfg"]
        sess = plan["sess"]
        tr = cfg.pluginmanager.get_plugin("terminalreporter")
        if tr is not None:
            cfg.pluginmanager.unregister(tr)
        cfg.hook.pytest_sessionfinish(session=sess, exitstatus=1)
        cfg._ensure_unconfigure()
        return {
            "ok": True,
            "collection_error": True,
            "backend_used": backend_label,
            "workers_used": 1,
            "passed": 0,
            "failed": 1,
            "skipped": 0,
            "failures": [{"node_id": "<collection>", "duration_ms": plan["collect_ms"], "longrepr": "Interrupted: errors during collection"}],
            "probes": [],
            "snapshot_updates": [],
            "cov_files_hit": 0,
            "cov_lines_hit": 0,
            "cov_file_lines": {},
            "dyn_reach": {},
            "file_durations_ms": {},
            "collect_ms": plan["collect_ms"],
            "exec_ms": 0.0,
            "sym_cases": 0,
            "direct_cases": 0,
        }

    cfg = plan["cfg"]
    sess = plan["sess"]
    all_items = plan["all_items"]
    units = plan["units"]
    pinned_w0 = plan["pinned_w0"]
    tr = cfg.pluginmanager.get_plugin("terminalreporter")
    if tr is not None:
        cfg.pluginmanager.unregister(tr)
    cfg.hook.pytest_sessionfinish(session=sess, exitstatus=0)
    cfg._ensure_unconfigure()

    if not units and not pinned_w0:
        return {
            "ok": True,
            "backend_used": backend_label,
            "workers_used": 1,
            "passed": 0,
            "failed": 0,
            "skipped": 0,
            "failures": [],
            "probes": [],
            "snapshot_updates": [],
            "cov_files_hit": 0,
            "cov_lines_hit": 0,
            "cov_file_lines": {},
            "dyn_reach": {},
            "file_durations_ms": {},
            "collect_ms": plan["collect_ms"],
            "exec_ms": 0.0,
            "sym_cases": 0,
            "direct_cases": 0,
        }

    pinned_nodeids = [all_items[i].nodeid for i in pinned_w0]
    unit_nodeids = [[all_items[i].nodeid for i in upayload] for (_ukind, upayload) in units]
    actual_workers = max(1, min(opts["workers"], max(1, len(unit_nodeids) + (1 if pinned_nodeids else 0))))
    enable_cov = bool(opts["enable_cov"])
    track_dyn_reach = bool(opts["track_dyn_reach"])
    timeout_sec = opts["timeout_sec"]
    max_hits = int(opts["max_hits"])

    q_token = secrets.token_hex(16)
    q_lock = threading.Lock()
    finish_lock = threading.Lock()
    next_unit = [0]
    stop_srv = threading.Event()
    srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    srv.bind(("127.0.0.1", 0))
    srv.listen(max(8, actual_workers * 2))
    srv.settimeout(0.1)
    q_port = srv.getsockname()[1]

    def _serve_worker(conn: socket.socket) -> None:
        holds_finish = False
        try:
            conn.settimeout(30.0)
            hdr = b""
            while b"\n" not in hdr and len(hdr) < 256:
                chunk = conn.recv(256 - len(hdr))
                if not chunk:
                    return
                hdr += chunk
            line, rest = hdr.split(b"\n", 1)
            if not hmac.compare_digest(line.decode("ascii", "ignore"), q_token):
                return
            conn.settimeout(None)
            buf = bytearray(rest)
            while True:
                while not buf:
                    chunk = conn.recv(64)
                    if not chunk:
                        return
                    buf.extend(chunk)
                op = buf.pop(0)
                if op == ord("C"):
                    with q_lock:
                        idx = next_unit[0]
                        if idx < len(unit_nodeids):
                            next_unit[0] = idx + 1
                        else:
                            idx = -1
                    conn.sendall(struct.pack("!i", idx))
                elif op == ord("F"):
                    finish_lock.acquire()
                    holds_finish = True
                    conn.sendall(b"K")
                elif op == ord("U"):
                    if holds_finish:
                        holds_finish = False
                        finish_lock.release()
                    conn.sendall(b"K")
                else:
                    return
        except OSError:
            pass
        finally:
            if holds_finish:
                try:
                    finish_lock.release()
                except RuntimeError:
                    pass
            try:
                conn.close()
            except OSError:
                pass

    def _accept_loop() -> None:
        while not stop_srv.is_set():
            try:
                conn, _ = srv.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            threading.Thread(target=_serve_worker, args=(conn,), daemon=True).start()

    acc_thread = threading.Thread(target=_accept_loop, daemon=True)
    acc_thread.start()

    tmp_dir = tempfile.mkdtemp(prefix="ryjin_spawn_")
    spec_path = os.path.join(tmp_dir, "spawn_spec.json")
    spec = {
        "root": str(root),
        "q_port": q_port,
        "q_token": q_token,
        "expected_nodeids": [it.nodeid for it in all_items],
        "pinned_nodeids": pinned_nodeids,
        "unit_nodeids": unit_nodeids,
        "targets": opts["targets"],
        "keyword": opts["keyword"],
        "markexpr": opts["markexpr"],
        "zero_assert": opts["zero_assert"],
        "locked_files": opts["locked_files"],
        "ignores": opts["ignores"],
        "override_ini": opts["override_ini"],
        "warnings_f": opts["warnings_f"],
        "shard": list(opts["shard"]) if opts["shard"] is not None else None,
        "resolved_seed": opts["resolved_seed"],
        "enable_cov": enable_cov,
        "track_dyn_reach": track_dyn_reach,
        "llm": opts["llm"],
        "llm_full_tb": opts["llm_full_tb"],
        "capture_locals": opts["capture_locals"],
        "probes": opts["probes"],
        "probe_vars": opts["probe_vars"],
        "max_hits": max_hits,
        "benchmark_disable": opts["benchmark_disable"],
        "benchmark_skip": opts["benchmark_skip"],
        "benchmark_only": opts["benchmark_only"],
        "disable_direct_call": opts["disable_direct_call"],
        "inline_snapshot_mode": opts["inline_snapshot_mode"],
        "has_empty_snapshot_call": opts["has_empty_snapshot_call"],
        "uses_inline_snapshot": opts["uses_inline_snapshot"],
        "snapshot_update": opts["snapshot_update"],
        "serialize_sessionfinish": bool(plan.get("has_custom_sessionfinish", False)),
    }
    Path(spec_path).write_text(json.dumps(spec), encoding="utf-8")

    spool_env = _SubprocessSpoolEnv(
        root_real,
        enable_cov=enable_cov,
        active=(enable_cov or track_dyn_reach),
    )
    procs: list[subprocess.Popen[bytes]] = []
    w_files: list[str] = []
    err_files: list[str] = []
    merged_cov: dict[str, set[int]] = {}
    merged_dyn_reach: dict[str, set[str]] = {}
    merged_durations: dict[str, float] = {}
    all_probes: list[dict[str, Any]] = []
    all_snapshot_updates: list[dict[str, Any]] = []
    all_failures: list[dict[str, Any]] = []
    worker_errors: list[str] = []
    tot_pass = 0
    tot_skip = 0
    timed_out_resp: dict[str, Any] | None = None
    host_script = str(Path(__file__).resolve())

    try:
        with spool_env:
            for w in range(actual_workers):
                wf = os.path.join(tmp_dir, f"w{w}.pkl")
                ef = os.path.join(tmp_dir, f"w{w}.stderr")
                w_files.append(wf)
                err_files.append(ef)
                # Redirect stderr to a file instead of a pipe so verbose workers never block
                # on OS pipe capacity while the coordinator waits for all subprocesses to exit.
                with open(ef, "wb") as err_fh:
                    procs.append(
                        subprocess.Popen(
                            [sys.executable, host_script, "--spawn-worker", spec_path, str(w), wf],
                            cwd=str(root),
                            stdin=subprocess.DEVNULL,
                            stdout=subprocess.DEVNULL,
                            stderr=err_fh,
                        )
                    )

            if timeout_sec is not None:
                deadline = time.monotonic() + max(0.0, timeout_sec)
                while True:
                    if all(p.poll() is not None for p in procs):
                        break
                    if time.monotonic() >= deadline:
                        for p in procs:
                            if p.poll() is None:
                                try:
                                    p.kill()
                                except OSError:
                                    pass
                        for p in procs:
                            try:
                                p.wait(timeout=2.0)
                            except Exception:
                                pass
                        timed_out_resp = _make_timeout_response(
                            backend_label=backend_label,
                            actual_workers=actual_workers,
                            timeout_sec=timeout_sec,
                            collect_ms=plan["collect_ms"],
                            t_exec0=t_exec0,
                            sym_cases=plan["sym_cases"],
                            direct_cases=plan["direct_cases"],
                        )
                        break
                    time.sleep(0.01)
            else:
                for p in procs:
                    p.wait()

            if timed_out_resp is None:
                for w, (proc, wf, ef) in enumerate(zip(procs, w_files, err_files)):
                    err_txt = ""
                    try:
                        err_txt = Path(ef).read_bytes()[-8192:].decode("utf-8", "replace").strip()
                    except OSError:
                        pass
                    if proc.returncode != 0:
                        detail = f": {err_txt}" if err_txt else ""
                        worker_errors.append(
                            f"spawn worker {w} (pid={proc.pid}) exited abnormally (code={proc.returncode}){detail}"
                        )
                        continue
                    p_w = Path(wf)
                    if not p_w.is_file():
                        worker_errors.append(
                            f"spawn worker {w} (pid={proc.pid}) exited without writing result file"
                        )
                        continue
                    try:
                        part = pickle.loads(p_w.read_bytes())
                    except Exception as exc:
                        worker_errors.append(f"spawn worker {w} (pid={proc.pid}) wrote invalid result: {exc}")
                        continue
                    tot_pass += int(part["passed"])
                    tot_skip += int(part["skipped"])
                    all_failures.extend(part["failures"])
                    for fn, lines in part["cov"].items():
                        merged_cov.setdefault(fn, set()).update(lines)
                    for mod_rel, tset in (part.get("dyn_reach") or {}).items():
                        merged_dyn_reach.setdefault(mod_rel, set()).update(tset)
                    for frel, ms in (part.get("file_durations_ms") or {}).items():
                        merged_durations[frel] = merged_durations.get(frel, 0.0) + float(ms)
                    all_probes.extend(part.get("probes") or ())
                    all_snapshot_updates.extend(part.get("snapshot_updates") or ())

                spool_env.merge_into(merged_cov, merged_dyn_reach)
    finally:
        stop_srv.set()
        try:
            srv.close()
        except OSError:
            pass
        acc_thread.join(timeout=1.0)
        shutil.rmtree(tmp_dir, ignore_errors=True)

    if timed_out_resp is not None:
        return timed_out_resp
    if worker_errors:
        return {
            "ok": False,
            "error": "; ".join(worker_errors),
            "backend_used": backend_label,
            "workers_used": actual_workers,
        }

    cov_file_lines = _normalize_cov_hits(merged_cov, root_real) if enable_cov else {}
    dyn_reach_out = _normalize_dyn_reach(merged_dyn_reach)
    probes_out = _finalize_probes(all_probes, max_hits)
    durations_out = {k: round(v, 2) for k, v in sorted(merged_durations.items())}
    exec_ms = round((time.perf_counter() - t_exec0) * 1000.0, 2)
    return {
        "ok": True,
        "backend_used": backend_label,
        "workers_used": actual_workers,
        "passed": tot_pass,
        "failed": len(all_failures),
        "skipped": tot_skip,
        "failures": all_failures,
        "probes": probes_out,
        "snapshot_updates": all_snapshot_updates,
        "cov_files_hit": len(cov_file_lines),
        "cov_lines_hit": sum(len(v) for v in cov_file_lines.values()),
        "cov_file_lines": cov_file_lines,
        "dyn_reach": dyn_reach_out,
        "file_durations_ms": durations_out,
        "collect_ms": plan["collect_ms"],
        "exec_ms": exec_ms,
        "sym_cases": plan["sym_cases"],
        "direct_cases": plan["direct_cases"],
    }


def run_spawn_worker_cli(spec_path: str, wid_str: str, out_pkl_path: str) -> None:
    wid = int(wid_str)
    spec = json.loads(Path(spec_path).read_text(encoding="utf-8"))
    root = Path(spec["root"]).resolve()
    snap_mod = None
    if spec.get("snapshot_update"):
        _configure_sys_path(root)
        import ryjin.snapshot  # noqa: F401
        _rsnap = sys.modules["ryjin.snapshot"]
        _rsnap._reset_update_mode(True)
        snap_mod = _rsnap

    plan = _build_session_and_plan(
        root=root,
        targets=list(spec["targets"]),
        keyword=spec["keyword"],
        markexpr=spec["markexpr"],
        zero_assert_files=list(spec["zero_assert"]),
        n_workers=1,
        in_subinterpreter=False,
        ignores=list(spec["ignores"]),
        override_ini=list(spec["override_ini"]),
        warnings_filters=list(spec["warnings_f"]),
        shard=tuple(spec["shard"]) if spec.get("shard") is not None else None,
        randomly_seed=spec["resolved_seed"],
        stateful_order_locked_files=list(spec["locked_files"]),
        benchmark_disable=bool(spec["benchmark_disable"]),
        benchmark_skip=bool(spec["benchmark_skip"]),
        benchmark_only=bool(spec["benchmark_only"]),
        disable_direct_call=bool(spec["disable_direct_call"]),
        allow_symbolic_groups=False,
        inline_snapshot_mode=spec.get("inline_snapshot_mode"),
        has_empty_snapshot_call=bool(spec.get("has_empty_snapshot_call", False)),
        uses_inline_snapshot=bool(spec.get("uses_inline_snapshot", False)),
        snapshot_update=bool(spec.get("snapshot_update", False)),
    )
    if plan["collection_failed"]:
        raise RuntimeError("collection failed inside spawn worker")

    tr = plan["cfg"].pluginmanager.get_plugin("terminalreporter")
    if tr is not None:
        plan["cfg"].pluginmanager.unregister(tr)

    collected_nodeids = [it.nodeid for it in plan["all_items"]]
    expected_nodeids = spec.get("expected_nodeids")
    if expected_nodeids is not None and collected_nodeids != list(expected_nodeids):
        missing = sorted(set(expected_nodeids) - set(collected_nodeids))[:5]
        extra = sorted(set(collected_nodeids) - set(expected_nodeids))[:5]
        raise RuntimeError(
            f"spawn worker {wid} collection diverged from coordinator "
            f"(missing={missing}, extra={extra}, expected={len(expected_nodeids)}, "
            f"actual={len(collected_nodeids)})"
        )
    nodeid_to_indices: dict[str, list[int]] = {}
    for idx, it in enumerate(plan["all_items"]):
        nodeid_to_indices.setdefault(it.nodeid, []).append(idx)
    nodeid_cursor: dict[str, int] = {}

    def _resolve_assigned_nodeid(nid: str) -> int:
        slots = nodeid_to_indices.get(nid)
        pos = nodeid_cursor.get(nid, 0)
        if not slots or pos >= len(slots):
            raise RuntimeError(
                f"spawn worker {wid} missing assigned node ID {nid!r} during collection"
            )
        nodeid_cursor[nid] = pos + 1
        return slots[pos]

    pinned_idxs = [_resolve_assigned_nodeid(nid) for nid in spec["pinned_nodeids"]]
    rebuilt_units: list[tuple[str, list[int]]] = []
    for nids in spec["unit_nodeids"]:
        idxs = [_resolve_assigned_nodeid(nid) for nid in nids]
        rebuilt_units.append(("std", idxs))
    plan["pinned_w0"] = pinned_idxs
    plan["units"] = rebuilt_units

    conn = socket.create_connection(("127.0.0.1", int(spec["q_port"])))
    conn.sendall(f"{spec['q_token']}\n".encode("ascii"))

    def _recv_exact(n: int) -> bytes:
        buf = bytearray()
        while len(buf) < n:
            ch = conn.recv(n - len(buf))
            if not ch:
                raise EOFError("spawn coordinator disconnected")
            buf.extend(ch)
        return bytes(buf)

    class _RemoteQueue:
        def get(self) -> int:
            conn.sendall(b"C")
            return struct.unpack("!i", _recv_exact(4))[0]

    serialize_finish = bool(spec.get("serialize_sessionfinish", False))
    try:
        part = _execute_shard_in_current_subinterp(
            plan=plan,
            root=root,
            wid=wid,
            work_q=_RemoteQueue(),
            enable_cov=bool(spec["enable_cov"]),
            finalize_session=False,
            track_dyn_reach=bool(spec["track_dyn_reach"]),
            llm=bool(spec["llm"]),
            llm_full_tb=bool(spec["llm_full_tb"]),
            capture_locals=bool(spec["capture_locals"]),
            probes=list(spec.get("probes") or ()),
            probe_vars=list(spec.get("probe_vars") or ()),
            max_hits=int(spec.get("max_hits", 1)),
            snapshot_update=False,
        )
        if serialize_finish:
            conn.sendall(b"F")
            _recv_exact(1)
        try:
            plan["cfg"].hook.pytest_sessionfinish(
                session=plan["sess"], exitstatus=1 if part["failures"] else 0
            )
            plan["cfg"]._ensure_unconfigure()
        finally:
            if serialize_finish:
                try:
                    conn.sendall(b"U")
                    _recv_exact(1)
                except OSError:
                    pass
    finally:
        try:
            conn.close()
        except OSError:
            pass

    if snap_mod is not None:
        part["snapshot_updates"] = snap_mod._drain_records()
        snap_mod._set_update_mode(False)

    tmp_out = f"{out_pkl_path}.tmp"
    Path(tmp_out).write_bytes(pickle.dumps(part, protocol=5))
    os.replace(tmp_out, out_pkl_path)
    os._exit(0)


def _execute_plan_forked(
    root: Path,
    plan: dict[str, Any],
    n_workers: int,
    enable_cov: bool,
    backend_label: str = "cow-fork",
    timeout_sec: float | None = None,
    track_dyn_reach: bool = False,
    llm: bool = False,
    llm_full_tb: bool = False,
    capture_locals: bool = False,
    probes: list[str] | None = None,
    probe_vars: list[str] | None = None,
    max_hits: int = 1,
    snapshot_update: bool = False,
) -> dict[str, Any]:
    t_exec0 = time.perf_counter()
    root_real = os.path.realpath(str(root))
    if plan["collection_failed"]:
        cfg = plan["cfg"]
        sess = plan["sess"]
        tr = cfg.pluginmanager.get_plugin("terminalreporter")
        if tr is not None:
            cfg.pluginmanager.unregister(tr)
        cfg.hook.pytest_sessionfinish(session=sess, exitstatus=1)
        cfg._ensure_unconfigure()
        return {
            "ok": True,
            "collection_error": True,
            "backend_used": backend_label,
            "workers_used": 1,
            "passed": 0,
            "failed": 1,
            "skipped": 0,
            "failures": [{"node_id": "<collection>", "duration_ms": plan["collect_ms"], "longrepr": "Interrupted: errors during collection"}],
            "probes": [],
            "snapshot_updates": [],
            "cov_files_hit": 0,
            "cov_lines_hit": 0,
            "cov_file_lines": {},
            "dyn_reach": {},
            "file_durations_ms": {},
            "collect_ms": plan["collect_ms"],
            "exec_ms": 0.0,
            "sym_cases": 0,
            "direct_cases": 0,
        }

    from _pytest.outcomes import Skipped, XFailed
    from _pytest.python import Class

    cfg = plan["cfg"]
    sess = plan["sess"]
    parent_base = plan["parent_base"]
    all_items = plan["all_items"]
    units = plan["units"]
    pinned_w0 = plan["pinned_w0"]
    direct_single = plan["direct_single"]
    s_direct = plan["s_direct"]
    t_direct = plan["t_direct"]
    zero_arg_setup = plan["zero_arg_setup"]
    zero_arg_teardown = plan["zero_arg_teardown"]

    if not units and not pinned_w0:
        return {
            "ok": True,
            "backend_used": backend_label,
            "workers_used": 1,
            "passed": 0,
            "failed": 0,
            "skipped": 0,
            "failures": [],
            "probes": [],
            "snapshot_updates": [],
            "cov_files_hit": 0,
            "cov_lines_hit": 0,
            "cov_file_lines": {},
            "dyn_reach": {},
            "file_durations_ms": {},
            "collect_ms": plan["collect_ms"],
            "exec_ms": 0.0,
            "sym_cases": 0,
            "direct_cases": 0,
        }

    # Do not fork if OS lacks fork or background threads exist (`Threads > 1`).
    if not hasattr(os, "fork") or fcntl is None or _process_threads_count() > 1:
        q_dummy: list[int] = list(range(len(units))) + [-1]

        class _LocalQueue:
            def __init__(self, items: list[int]) -> None:
                self._it = iter(items)

            def get(self) -> int:
                return next(self._it, -1)

        tr = cfg.pluginmanager.get_plugin("terminalreporter")
        if tr is not None:
            cfg.pluginmanager.unregister(tr)

        spool_env = _SubprocessSpoolEnv(
            root_real,
            enable_cov=enable_cov,
            active=(enable_cov or track_dyn_reach),
        )
        with spool_env:
            if timeout_sec is not None:
                result_box: list[dict[str, Any]] = []
                err_box: list[BaseException] = []

                def _run_serial() -> None:
                    try:
                        result_box.append(
                            _execute_shard_in_current_subinterp(
                                plan=plan,
                                root=root,
                                wid=0,
                                work_q=_LocalQueue(q_dummy),
                                enable_cov=enable_cov,
                                finalize_session=True,
                                track_dyn_reach=track_dyn_reach,
                                llm=llm,
                                llm_full_tb=llm_full_tb,
                                capture_locals=capture_locals,
                                probes=probes,
                                probe_vars=probe_vars,
                                max_hits=max_hits,
                            )
                        )
                    except BaseException as exc:
                        err_box.append(exc)

                th = threading.Thread(target=_run_serial, daemon=True)
                th.start()
                th.join(timeout=max(0.0, timeout_sec))
                if th.is_alive():
                    return _make_timeout_response(
                        backend_label="inproc-serial",
                        actual_workers=1,
                        timeout_sec=timeout_sec,
                        collect_ms=plan["collect_ms"],
                        t_exec0=t_exec0,
                        sym_cases=plan["sym_cases"],
                        direct_cases=plan["direct_cases"],
                        force_daemon_exit=True,
                    )
                if err_box:
                    raise err_box[0]
                part = result_box[0]
            else:
                part = _execute_shard_in_current_subinterp(
                    plan=plan,
                    root=root,
                    wid=0,
                    work_q=_LocalQueue(q_dummy),
                    enable_cov=enable_cov,
                    finalize_session=True,
                    track_dyn_reach=track_dyn_reach,
                    llm=llm,
                    llm_full_tb=llm_full_tb,
                    capture_locals=capture_locals,
                    probes=probes,
                    probe_vars=probe_vars,
                    max_hits=max_hits,
                )

            merged_cov_s: dict[str, set[int]] = {k: set(v) for k, v in part["cov"].items()}
            merged_reach_s: dict[str, set[str]] = {
                k: set(v) for k, v in (part.get("dyn_reach") or {}).items()
            }
            spool_env.merge_into(merged_cov_s, merged_reach_s)

        cov_file_lines_s = _normalize_cov_hits(merged_cov_s, root_real) if enable_cov else {}
        dyn_reach_s = _normalize_dyn_reach(merged_reach_s)
        durations_s = {k: round(v, 2) for k, v in sorted((part.get("file_durations_ms") or {}).items())}
        probes_s = _finalize_probes(list(part.get("probes") or ()), max_hits)
        return {
            "ok": True,
            "backend_used": "inproc-serial",
            "workers_used": 1,
            "passed": part["passed"],
            "failed": len(part["failures"]),
            "skipped": part["skipped"],
            "failures": part["failures"],
            "probes": probes_s,
            "cov_files_hit": len(cov_file_lines_s),
            "cov_lines_hit": sum(len(v) for v in cov_file_lines_s.values()),
            "cov_file_lines": cov_file_lines_s,
            "dyn_reach": dyn_reach_s,
            "file_durations_ms": durations_s,
            "collect_ms": plan["collect_ms"],
            "exec_ms": part["ms"],
            "sym_cases": plan["sym_cases"],
            "direct_cases": plan["direct_cases"],
        }

    call_setup = (
        None
        if not zero_arg_setup
        else (zero_arg_setup[0] if len(zero_arg_setup) == 1 else (lambda: [fn() for fn in zero_arg_setup]))
    )
    call_teardown = (
        None
        if not zero_arg_teardown
        else (zero_arg_teardown[0] if len(zero_arg_teardown) == 1 else (lambda: [fn() for fn in zero_arg_teardown]))
    )

    actual_workers = max(1, min(n_workers, max(1, len(units) + (1 if pinned_w0 else 0))))
    shm = mmap.mmap(-1, 64)
    shm.write(struct.pack("i", 0))
    shm.seek(0)

    tmp_dir = tempfile.mkdtemp(prefix="ryjin_run_")
    lock_path = os.path.join(tmp_dir, "queue.lock")
    open(lock_path, "w").close()
    finish_lock_path = os.path.join(tmp_dir, "finish.lock")
    open(finish_lock_path, "w").close()
    serialize_finish = bool(plan.get("has_custom_sessionfinish", False))
    prefix = root_real if root_real.endswith(os.sep) else root_real + os.sep
    update_env_test = enable_cov or track_dyn_reach

    spool_env = _SubprocessSpoolEnv(
        root_real,
        enable_cov=enable_cov,
        active=(enable_cov or track_dyn_reach),
    )

    pids: list[int] = []
    w_files: list[str] = []
    statuses: list[int] = []
    tot_pass = 0
    tot_skip = 0
    all_failures: list[dict[str, Any]] = []
    merged_cov: dict[str, set[int]] = {}
    merged_dyn_reach: dict[str, set[str]] = {}
    merged_durations: dict[str, float] = {}
    all_probes: list[dict[str, Any]] = []
    all_snapshot_updates: list[dict[str, Any]] = []
    worker_errors: list[str] = []
    timed_out_resp: dict[str, Any] | None = None

    try:
        with spool_env:
            gc.collect()
            # Do NOT call gc.freeze() when Hypothesis tests exist.
            if not plan["has_hypothesis"]:
                gc.freeze()

            sys.stdout.flush()
            sys.stderr.flush()

            for w in range(actual_workers):
                wf = os.path.join(tmp_dir, f"w{w}.pkl")
                w_files.append(wf)
                pid = os.fork()
                if pid == 0:
                    lf = None
                    probe_mgr: _RyjinProbeManager | None = None
                    try:
                        import warnings as _w
                        with _w.catch_warnings():
                            _w.simplefilter("ignore", DeprecationWarning)
                            asyncio.set_event_loop(None)
                        # Open lock file AFTER fork() so each child owns a distinct kernel open file description.
                        lf = open(lock_path, "r+")
                        lock_fd = lf.fileno()

                        if parent_base is not None and hasattr(cfg, "_tmp_path_factory"):
                            wbase = parent_base / f"gw{w}"
                            wbase.mkdir(parents=True, exist_ok=True)
                            cfg._tmp_path_factory._basetemp = wbase
                            if hasattr(cfg, "_tmpdirhandler"):
                                cfg._tmpdirhandler._basetemp = wbase

                        tr = cfg.pluginmanager.get_plugin("terminalreporter")
                        if tr is not None:
                            cfg.pluginmanager.unregister(tr)

                        if probes:
                            probe_specs = _parse_probe_specs(probes, root)
                            if probe_specs:
                                probe_mgr = _RyjinProbeManager(root_real, probe_specs, probe_vars, max_hits)
                                probe_mgr.install()

                        snap_mod = None
                        if snapshot_update:
                            import ryjin.snapshot  # noqa: F401
                            _rsnap = sys.modules["ryjin.snapshot"]
                            _rsnap._reset_update_mode(True)
                            snap_mod = _rsnap

                        mon = getattr(sys, "monitoring", None)
                        cov_hits: dict[str, set[int]] = {}
                        dyn_reach: dict[str, set[str]] = {}
                        file_durations_ms: dict[str, float] = {}
                        active_test_rel = [""]
                        fn_rel_cache: dict[str, str] = {}
                        cov_active = False

                        def _cov_rel(fn: str) -> str:
                            cached = fn_rel_cache.get(fn)
                            if cached is not None:
                                return cached
                            if not fn or fn.startswith("<"):
                                fn_rel_cache[fn] = ""
                                return ""
                            real = os.path.realpath(fn)
                            if real == _HOST_FILE_REAL or not real.startswith(prefix):
                                fn_rel_cache[fn] = ""
                                return ""
                            rel = real[len(prefix) :].replace("\\", "/")
                            if _is_excluded_rel_parts(rel):
                                fn_rel_cache[fn] = ""
                                return ""
                            fn_rel_cache[fn] = rel
                            return rel

                        if enable_cov and mon is not None:
                            try:
                                disable = mon.DISABLE
                                mon.use_tool_id(COVERAGE_TOOL_ID, "ryjin_cov")

                                def on_line(code: Any, line: int) -> Any:
                                    rel = _cov_rel(code.co_filename)
                                    if rel:
                                        s = cov_hits.get(rel)
                                        if s is None:
                                            s = set()
                                            cov_hits[rel] = s
                                        s.add(line)
                                        if track_dyn_reach and active_test_rel[0] and not _is_test_rel_path(rel):
                                            dyn_reach.setdefault(rel, set()).add(active_test_rel[0])
                                    return disable

                                mon.register_callback(COVERAGE_TOOL_ID, mon.events.LINE, on_line)
                                mon.set_events(COVERAGE_TOOL_ID, mon.events.LINE)
                                cov_active = True
                            except Exception:
                                cov_active = False

                        counts = [0, int(plan.get("collect_skipped", 0)) if w == 0 else 0, 0]
                        failures: list[dict[str, Any]] = []
                        pending_fail_refs: dict[tuple[str, str], dict[str, Any]] = {}

                        def _build_fail_entry(report: Any, prefix_txt: str = "") -> dict[str, Any]:
                            raw_txt = getattr(report, "longreprtext", None) or str(report.longrepr)
                            if prefix_txt:
                                raw_txt = f"{prefix_txt}{raw_txt}"
                            msg = _format_llm_longrepr_text(raw_txt, root_real) if (llm and not llm_full_tb) else raw_txt
                            entry: dict[str, Any] = {
                                "node_id": report.nodeid,
                                "duration_ms": round(getattr(report, "duration", 0.0) * 1000.0, 2),
                                "longrepr": msg,
                            }
                            if capture_locals:
                                entry["locals"] = None
                            pending_fail_refs[(report.nodeid, getattr(report, "when", "call"))] = entry
                            return entry

                        class Rec:
                            def pytest_runtest_logreport(self, report: Any) -> None:
                                if type(report).__name__ == "SubtestReport":
                                    if report.failed:
                                        failures.append(_build_fail_entry(report))
                                    elif report.skipped:
                                        counts[1] += 1
                                    return
                                if report.when == "call":
                                    if report.outcome == "passed":
                                        counts[0] += 1
                                    elif report.outcome == "skipped":
                                        counts[1] += 1
                                    elif report.outcome == "xfailed":
                                        counts[2] += 1
                                    else:
                                        failures.append(_build_fail_entry(report))
                                elif report.when == "setup" and report.skipped:
                                    counts[1] += 1
                                elif report.failed:
                                    failures.append(_build_fail_entry(report, prefix_txt=f"error_{report.when}: "))

                            def pytest_exception_interact(self, node: Any, call: Any, report: Any) -> None:
                                if not report.failed or getattr(call, "excinfo", None) is None:
                                    return
                                if not (capture_locals or (llm and not llm_full_tb)):
                                    return
                                excinfo = call.excinfo
                                exc_type = excinfo.type
                                exc_val = excinfo.value
                                tb = getattr(exc_val, "__traceback__", None)
                                if not isinstance(tb, types.TracebackType):
                                    raw_tb = getattr(excinfo, "tb", None)
                                    tb = raw_tb if isinstance(raw_tb, types.TracebackType) else None
                                key = (report.nodeid, getattr(report, "when", "call"))
                                entry = pending_fail_refs.pop(key, None) or pending_fail_refs.pop(
                                    (getattr(node, "nodeid", report.nodeid), getattr(report, "when", "call")),
                                    None,
                                )
                                if entry is not None and tb is not None:
                                    if llm and not llm_full_tb:
                                        entry["longrepr"] = _format_llm_traceback(exc_type, exc_val, tb, root_real)
                                    if capture_locals:
                                        entry["locals"] = _extract_tb_locals(tb, root_real)
                                tb = None
                                exc_val = None

                        cfg.pluginmanager.register(Rec(), f"ryjin_rec_{w}")
                        devnull_out = io.StringIO()
                        devnull_err = io.StringIO()

                        def claim_unit() -> int:
                            fcntl.flock(lock_fd, fcntl.LOCK_EX)
                            try:
                                shm.seek(0)
                                u_idx = struct.unpack("i", shm.read(4))[0]
                                if u_idx < len(units):
                                    shm.seek(0)
                                    shm.write(struct.pack("i", u_idx + 1))
                                return u_idx
                            finally:
                                fcntl.flock(lock_fd, fcntl.LOCK_UN)

                        def next_after_unit(next_u_idx: int) -> Any:
                            if next_u_idx >= len(units):
                                return None
                            nkind, npayload = units[next_u_idx]
                            if nkind == "sym" or not npayload:
                                return sess
                            first_idx = npayload[0]
                            return sess if direct_single[first_idx] else all_items[first_idx]

                        def run_std_indices(indices: list[int], unit_next: Any = None) -> None:
                            for pos_i, k in enumerate(indices):
                                it = all_items[k]
                                rel_it = _normalize_rel_posix(str(it.path), root_real)
                                active_test_rel[0] = rel_it
                                if update_env_test:
                                    os.environ["RYJIN_ACTIVE_TEST_FILE"] = rel_it
                                t_it0 = time.perf_counter()
                                try:
                                    if direct_single[k]:
                                        if sess._setupstate.stack:
                                            sess._setupstate.teardown_exact(sess)
                                        params = it.callspec.params if hasattr(it, "callspec") else {}
                                        cls_p = it.getparent(Class)
                                        nxt = all_items[indices[pos_i + 1]] if pos_i + 1 < len(indices) else unit_next
                                        orig_out, orig_err = sys.stdout, sys.stderr
                                        sys.stdout, sys.stderr = devnull_out, devnull_err
                                        try:
                                            for sfn, sargs in s_direct:
                                                sfn(item=it) if "item" in sargs else sfn()
                                            if cls_p is not None:
                                                getattr(cls_p.obj(), it.originalname)(**params)
                                            else:
                                                it.obj(**params)
                                            counts[0] += 1
                                        except Skipped:
                                            counts[1] += 1
                                        except XFailed:
                                            counts[2] += 1
                                        except BaseException as exc:
                                            tb = exc.__traceback__
                                            msg = (
                                                _format_llm_traceback(type(exc), exc, tb, root_real)
                                                if (llm and not llm_full_tb)
                                                else "".join(traceback.format_exception(type(exc), exc, tb))
                                            )
                                            fail_entry: dict[str, Any] = {
                                                "node_id": it.nodeid,
                                                "duration_ms": round((time.perf_counter() - t_it0) * 1000.0, 2),
                                                "longrepr": msg,
                                            }
                                            if capture_locals:
                                                fail_entry["locals"] = _extract_tb_locals(tb, root_real)
                                            failures.append(fail_entry)
                                        finally:
                                            try:
                                                for tfn, targs in t_direct:
                                                    kw = {}
                                                    if "item" in targs:
                                                        kw["item"] = it
                                                    if "nextitem" in targs:
                                                        kw["nextitem"] = nxt
                                                    tfn(**kw) if kw else tfn()
                                            finally:
                                                sys.stdout, sys.stderr = orig_out, orig_err
                                                if devnull_out.tell():
                                                    devnull_out.seek(0)
                                                    devnull_out.truncate(0)
                                                if devnull_err.tell():
                                                    devnull_err.seek(0)
                                                    devnull_err.truncate(0)
                                    else:
                                        fnames = getattr(it, "fixturenames", ())
                                        uses_pytester = "pytester" in fnames or "testdir" in fnames
                                        if not uses_pytester:
                                            os.environ["PYTEST_XDIST_WORKER"] = f"gw{w}"
                                        else:
                                            os.environ.pop("PYTEST_XDIST_WORKER", None)
                                        nxt_idx = indices[pos_i + 1] if pos_i + 1 < len(indices) else None
                                        if nxt_idx is not None:
                                            nxt = sess if direct_single[nxt_idx] else all_items[nxt_idx]
                                        else:
                                            nxt = unit_next
                                        cfg.hook.pytest_runtest_protocol(item=it, nextitem=nxt)
                                finally:
                                    dt_ms = (time.perf_counter() - t_it0) * 1000.0
                                    file_durations_ms[rel_it] = file_durations_ms.get(rel_it, 0.0) + dt_ms

                        pending_u: int | None = None
                        if w == 0 and pinned_w0:
                            pending_u = claim_unit()
                            run_std_indices(pinned_w0, next_after_unit(pending_u))

                        curr_u = claim_unit() if pending_u is None else pending_u
                        while curr_u < len(units):
                            next_u = claim_unit()
                            ukind, upayload = units[curr_u]
                            if ukind == "sym":
                                if sess._setupstate.stack:
                                    sess._setupstate.teardown_exact(sess)
                                vc = all_items[upayload]
                                rel_vc = _normalize_rel_posix(str(vc.path), root_real)
                                active_test_rel[0] = rel_vc
                                if update_env_test:
                                    os.environ["RYJIN_ACTIVE_TEST_FILE"] = rel_vc
                                orig_out, orig_err = sys.stdout, sys.stderr
                                sys.stdout, sys.stderr = devnull_out, devnull_err
                                t_sym0 = time.perf_counter()
                                try:
                                    p_a, s_a, x_a, f_a = _run_symbolic_group(
                                        vc,
                                        call_setup,
                                        call_teardown,
                                        root_real=root_real,
                                        llm=llm,
                                        llm_full_tb=llm_full_tb,
                                        capture_locals=capture_locals,
                                    )
                                    counts[0] += p_a
                                    counts[1] += s_a
                                    counts[2] += x_a
                                    if f_a:
                                        failures.extend(f_a)
                                finally:
                                    file_durations_ms[rel_vc] = file_durations_ms.get(rel_vc, 0.0) + (
                                        (time.perf_counter() - t_sym0) * 1000.0
                                    )
                                    sys.stdout, sys.stderr = orig_out, orig_err
                                    if devnull_out.tell():
                                        devnull_out.seek(0)
                                        devnull_out.truncate(0)
                                    if devnull_err.tell():
                                        devnull_err.seek(0)
                                        devnull_err.truncate(0)
                            else:
                                run_std_indices(upayload, next_after_unit(next_u))
                            curr_u = next_u

                        sess._setupstate.teardown_exact(None)
                        if probe_mgr is not None:
                            collected_probes = probe_mgr.results()
                            probe_mgr.uninstall()
                            probe_mgr = None
                        else:
                            collected_probes = []
                        if cov_active and mon is not None:
                            try:
                                mon.set_events(COVERAGE_TOOL_ID, 0)
                                mon.register_callback(COVERAGE_TOOL_ID, mon.events.LINE, None)
                                mon.free_tool_id(COVERAGE_TOOL_ID)
                            except Exception:
                                pass
                        if serialize_finish:
                            with open(finish_lock_path, "r+") as flf:
                                fcntl.flock(flf.fileno(), fcntl.LOCK_EX)
                                try:
                                    cfg.hook.pytest_sessionfinish(session=sess, exitstatus=1 if failures else 0)
                                    cfg._ensure_unconfigure()
                                finally:
                                    fcntl.flock(flf.fileno(), fcntl.LOCK_UN)
                        else:
                            cfg.hook.pytest_sessionfinish(session=sess, exitstatus=1 if failures else 0)
                            cfg._ensure_unconfigure()
                        child_snap_updates = snap_mod._drain_records() if snap_mod is not None else []
                        if snap_mod is not None:
                            snap_mod._set_update_mode(False)
                        if lf is not None:
                            lf.close()
                        Path(wf).write_bytes(
                            pickle.dumps((
                                counts[0],
                                counts[1],
                                counts[2],
                                failures,
                                cov_hits,
                                dyn_reach,
                                file_durations_ms,
                                collected_probes,
                                child_snap_updates,
                            ))
                        )
                        os._exit(0)
                    except BaseException as exc:
                        if probe_mgr is not None:
                            try:
                                probe_mgr.uninstall()
                            except Exception:
                                pass
                        try:
                            sys.stderr.write(f"ryjin worker {w} crashed: {exc}\n{traceback.format_exc()}\n")
                            sys.stderr.flush()
                        except Exception:
                            pass
                        os._exit(2)
                else:
                    pids.append(pid)

            if timeout_sec is not None:
                deadline = time.monotonic() + max(0.0, timeout_sec)
                remaining = set(pids)
                pid_status: dict[int, int] = {}
                while remaining:
                    for pid in list(remaining):
                        wpid, st = os.waitpid(pid, os.WNOHANG)
                        if wpid == pid:
                            pid_status[pid] = st
                            remaining.remove(pid)
                    if not remaining:
                        break
                    if time.monotonic() >= deadline:
                        for pid in list(remaining):
                            try:
                                os.kill(pid, signal.SIGKILL)
                            except OSError:
                                pass
                        for pid in list(remaining):
                            try:
                                os.waitpid(pid, 0)
                            except OSError:
                                pass
                        timed_out_resp = _make_timeout_response(
                            backend_label=backend_label,
                            actual_workers=actual_workers,
                            timeout_sec=timeout_sec,
                            collect_ms=plan["collect_ms"],
                            t_exec0=t_exec0,
                            sym_cases=plan["sym_cases"],
                            direct_cases=plan["direct_cases"],
                        )
                        break
                    time.sleep(0.01)
                if timed_out_resp is None:
                    statuses = [pid_status[pid] for pid in pids]
            else:
                for pid in pids:
                    _, status = os.waitpid(pid, 0)
                    statuses.append(status)

            if timed_out_resp is None:
                for w, (pid, status, wf) in enumerate(zip(pids, statuses, w_files)):
                    if not (os.WIFEXITED(status) and os.WEXITSTATUS(status) == 0):
                        sig = os.WTERMSIG(status) if os.WIFSIGNALED(status) else None
                        code = os.WEXITSTATUS(status) if os.WIFEXITED(status) else None
                        worker_errors.append(
                            f"worker {w} (pid={pid}) exited abnormally (code={code}, signal={sig})"
                        )
                        continue
                    p_w = Path(wf)
                    if not p_w.is_file():
                        worker_errors.append(
                            f"worker {w} (pid={pid}) exited without writing result file"
                        )
                        continue
                    try:
                        p_c, s_c, x_c, f_l, ch, dr, fdurs, cprobes, csnaps = pickle.loads(p_w.read_bytes())
                    except Exception as exc:
                        worker_errors.append(f"worker {w} (pid={pid}) wrote invalid result: {exc}")
                        continue
                    tot_pass += p_c
                    tot_skip += s_c + x_c
                    all_failures.extend(f_l)
                    for fn, lines in ch.items():
                        merged_cov.setdefault(fn, set()).update(lines)
                    for mod_rel, tset in dr.items():
                        merged_dyn_reach.setdefault(mod_rel, set()).update(tset)
                    for frel, ms in fdurs.items():
                        merged_durations[frel] = merged_durations.get(frel, 0.0) + float(ms)
                    all_probes.extend(cprobes)
                    all_snapshot_updates.extend(csnaps)

                spool_env.merge_into(merged_cov, merged_dyn_reach)
    finally:
        for wf in w_files:
            try:
                Path(wf).unlink(missing_ok=True)
            except OSError:
                pass
        try:
            if os.path.exists(lock_path):
                os.unlink(lock_path)
            if os.path.exists(finish_lock_path):
                os.unlink(finish_lock_path)
            if os.path.exists(tmp_dir):
                os.rmdir(tmp_dir)
        except OSError:
            pass
        shm.close()

    if timed_out_resp is not None:
        return timed_out_resp

    if worker_errors:
        return {
            "ok": False,
            "error": "; ".join(worker_errors),
            "backend_used": backend_label,
            "workers_used": actual_workers,
        }

    cov_file_lines = _normalize_cov_hits(merged_cov, root_real) if enable_cov else {}
    dyn_reach_out = _normalize_dyn_reach(merged_dyn_reach)
    probes_out = _finalize_probes(all_probes, max_hits)
    durations_out = {k: round(v, 2) for k, v in sorted(merged_durations.items())}
    exec_ms = round((time.perf_counter() - t_exec0) * 1000.0, 2)
    return {
        "ok": True,
        "backend_used": backend_label,
        "workers_used": actual_workers,
        "passed": tot_pass,
        "failed": len(all_failures),
        "skipped": tot_skip,
        "failures": all_failures,
        "probes": probes_out,
        "snapshot_updates": all_snapshot_updates,
        "cov_files_hit": len(cov_file_lines),
        "cov_lines_hit": sum(len(v) for v in cov_file_lines.values()),
        "cov_file_lines": cov_file_lines,
        "dyn_reach": dyn_reach_out,
        "file_durations_ms": durations_out,
        "collect_ms": plan["collect_ms"],
        "exec_ms": exec_ms,
        "sym_cases": plan["sym_cases"],
        "direct_cases": plan["direct_cases"],
    }


_MAX_RPC_BYTES = 64 * 1024 * 1024
_MANIFEST_SKIP_DIRS = frozenset({
    "__pycache__", "venv", "env", "node_modules", "target", "build", "dist", "site", "docs",
})
_CONFIG_FILES = ("pyproject.toml", "pytest.ini", ".pytest.ini", "tox.ini", "setup.cfg")


def _compute_repo_py_manifest(root: Path) -> dict[str, tuple[int, int]]:
    """Fast stat snapshot of all first-party Python files and pytest configs for warm freshness."""
    manifest: dict[str, tuple[int, int]] = {}
    for cfg_name in _CONFIG_FILES:
        cp = root / cfg_name
        if cp.is_file():
            try:
                st = os.stat(cp)
                manifest[str(cp)] = (st.st_mtime_ns, st.st_size)
            except OSError:
                pass
    root_str = str(root)
    for dirpath, dirnames, filenames in os.walk(root_str):
        rel_dir = os.path.relpath(dirpath, root_str).replace("\\", "/")
        dirnames[:] = [
            dn
            for dn in dirnames
            if not dn.startswith(".")
            and dn not in _MANIFEST_SKIP_DIRS
            and not (dn == "data" and (rel_dir == "tests" or rel_dir.startswith("tests/")))
        ]
        for fn in filenames:
            if fn.endswith(".py"):
                fp = os.path.join(dirpath, fn)
                try:
                    st = os.stat(fp)
                    manifest[fp] = (st.st_mtime_ns, st.st_size)
                except OSError:
                    pass
    return manifest


def _prewarm_deps_only(root: Path) -> dict[str, tuple[int, int]]:
    """Pre-warm pytest core and common third-party packages without caching first-party modules."""
    _configure_sys_path(root)
    os.environ["PYTEST_DISABLE_PLUGIN_AUTOLOAD"] = "1"
    _prewarm_main_cext_imports()

    for heavy_third_party in ("pydantic", "jinja2", "yaml", "jsonschema", "black", "isort", "msgspec", "graphql"):
        try:
            __import__(heavy_third_party)
        except Exception:
            pass

    _configure_sys_path(root)
    gc.collect()
    return _compute_repo_py_manifest(root)


def _evict_changed_first_party_modules(root: Path, old_manifest: dict[str, tuple[int, int]], new_manifest: dict[str, tuple[int, int]]) -> list[str]:
    changed_paths = {
        fp for fp, stamp in new_manifest.items() if old_manifest.get(fp) != stamp
    } | (set(old_manifest.keys()) - set(new_manifest.keys()))
    if not changed_paths:
        return []

    root_str = os.path.normcase(os.path.realpath(str(root)))
    evicted: list[str] = []
    for mname, mobj in list(sys.modules.items()):
        mfile = getattr(mobj, "__file__", None) if mobj is not None else None
        if not mfile:
            continue
        mreal = os.path.normcase(os.path.realpath(mfile))
        if (
            mreal.startswith(root_str)
            and f"{os.sep}.venv" not in mreal
            and "/.venv" not in mreal
            and "\\.venv" not in mreal
        ):
            sys.modules.pop(mname, None)
            evicted.append(mname)
    importlib.invalidate_caches()
    linecache.checkcache()
    return evicted


def _send_msg(conn: socket.socket, payload: dict[str, Any]) -> None:
    raw = json.dumps(payload, ensure_ascii=False).encode("utf-8")
    if len(raw) > _MAX_RPC_BYTES:
        raise ValueError(f"RPC response exceeds {_MAX_RPC_BYTES} bytes ({len(raw)})")
    conn.sendall(struct.pack("!I", len(raw)) + raw)


def _recv_msg(conn: socket.socket) -> dict[str, Any] | None:
    hdr = b""
    while len(hdr) < 4:
        chunk = conn.recv(4 - len(hdr))
        if not chunk:
            return None
        hdr += chunk
    (length,) = struct.unpack("!I", hdr)
    if length > _MAX_RPC_BYTES:
        raise ValueError(f"RPC request exceeds {_MAX_RPC_BYTES} bytes ({length})")
    body = b""
    while len(body) < length:
        chunk = conn.recv(min(65536, length - len(body)))
        if not chunk:
            return None
        body += chunk
    return json.loads(body.decode("utf-8"))


def _parse_shard_spec(raw_shard: Any) -> tuple[int, int] | None:
    if raw_shard is None:
        return None
    if not isinstance(raw_shard, (list, tuple)) or len(raw_shard) != 2:
        raise ValueError(f"invalid shard specification: {raw_shard!r}")
    m, n = int(raw_shard[0]), int(raw_shard[1])
    if n < 1 or m < 1 or m > n:
        raise ValueError(f"invalid shard specification: {m}/{n}")
    return (m, n)


def _extract_run_options(root: Path, req: dict[str, Any]) -> dict[str, Any]:
    raw_timeout = req.get("timeout_sec")
    timeout_sec = float(raw_timeout) if raw_timeout is not None else None
    shard = _parse_shard_spec(req.get("shard"))
    resolved_seed = _resolve_randomly_seed(root, req.get("randomly_seed"))
    llm = bool(req.get("llm", False))
    llm_full_tb = bool(req.get("llm_full_tb", False))
    capture_locals = bool(req.get("locals", False))
    probes: list[str] = list(req.get("probes") or [])
    probe_vars: list[str] = list(req.get("probe_vars") or [])
    max_hits = max(1, int(req.get("max_hits", 1)))
    benchmark_disable = bool(req.get("benchmark_disable", False))
    benchmark_skip = bool(req.get("benchmark_skip", False))
    benchmark_only = bool(req.get("benchmark_only", False))
    inline_snapshot_mode = req.get("inline_snapshot_mode")
    has_empty_snapshot_call = bool(req.get("has_empty_snapshot_call", False))
    uses_inline_snapshot = bool(req.get("uses_inline_snapshot", False))
    snapshot_update = bool(req.get("snapshot_update", False))
    mutating_snap = _is_mutating_inline_snapshot_mode(inline_snapshot_mode)
    return {
        "targets": list(req.get("targets") or []),
        "keyword": req.get("keyword"),
        "markexpr": req.get("markexpr"),
        "workers": max(1, int(req.get("workers", 1))),
        "enable_cov": bool(req.get("cov", False)),
        "track_dyn_reach": bool(req.get("track_dyn_reach", False)),
        "zero_assert": list(req.get("zero_assert_files") or []),
        "locked_files": list(req.get("stateful_order_locked_files") or []),
        "ignores": list(req.get("ignores") or []),
        "override_ini": list(req.get("override_ini") or []),
        "warnings_f": list(req.get("warnings") or []),
        "requested_backend": req.get("backend") or "auto",
        "timeout_sec": timeout_sec,
        "shard": shard,
        "resolved_seed": resolved_seed,
        "llm": llm,
        "llm_full_tb": llm_full_tb,
        "capture_locals": capture_locals,
        "probes": probes,
        "probe_vars": probe_vars,
        "max_hits": max_hits,
        "benchmark_disable": benchmark_disable,
        "benchmark_skip": benchmark_skip,
        "benchmark_only": benchmark_only,
        "inline_snapshot_mode": inline_snapshot_mode,
        "has_empty_snapshot_call": has_empty_snapshot_call,
        "uses_inline_snapshot": uses_inline_snapshot,
        "snapshot_update": snapshot_update,
        "disable_direct_call": (
            llm
            or capture_locals
            or bool(probes)
            or (resolved_seed is not None)
            or snapshot_update
            or mutating_snap
        ),
    }


def _serve_loop(
    srv: socket.socket,
    root: Path,
    cleanup_path: str,
    boot_ms: float,
    manifest: dict[str, tuple[int, int]],
    auth_token: str | None = None,
) -> None:
    plan_cache: dict[tuple[Any, ...], dict[str, Any]] = {}
    subinterp_pools: dict[tuple[Any, ...], SubInterpreterPlanPool] = {}
    pep734_incompatible_keys: set[tuple[Any, ...]] = set()

    def _close_all_subinterp_pools() -> None:
        for pool in subinterp_pools.values():
            pool.close()
        subinterp_pools.clear()

    def _unlink_cleanup() -> None:
        if cleanup_path and os.path.exists(cleanup_path):
            try:
                os.unlink(cleanup_path)
            except OSError:
                pass

    def _cleanup(*_: Any) -> None:
        _close_all_subinterp_pools()
        try:
            srv.close()
        except Exception:
            pass
        _unlink_cleanup()
        os._exit(0)

    signal.signal(signal.SIGTERM, _cleanup)
    signal.signal(signal.SIGINT, _cleanup)

    while True:
        conn, _ = srv.accept()
        with conn:
            try:
                conn.settimeout(5.0)
                req = _recv_msg(conn)
                conn.settimeout(None)
            except (TimeoutError, OSError, ValueError, json.JSONDecodeError):
                continue
            if req is None:
                continue
            if auth_token is not None:
                if not hmac.compare_digest(str(req.get("auth_token", "")), auth_token):
                    try:
                        _send_msg(conn, {"ok": False, "error": "unauthorized"})
                    except OSError:
                        pass
                    continue
            cmd = req.get("cmd")
            if cmd == "status":
                _send_msg(conn, {
                    "ok": True,
                    "pid": os.getpid(),
                    "boot_ms": boot_ms,
                    "cached_plans": len(plan_cache) + len(subinterp_pools),
                    "pep734_pools": len(subinterp_pools),
                    "pep734_supported": _pep734_ci is not None and sys.version_info >= (3, 14),
                    "gil_enabled": getattr(sys, "_is_gil_enabled", lambda: True)(),
                    "tracked_files": len(manifest),
                    "python": sys.version.split()[0],
                })
            elif cmd == "stop":
                _send_msg(conn, {"ok": True, "stopped": True})
                try:
                    conn.shutdown(socket.SHUT_WR)
                except OSError:
                    pass
                try:
                    conn.close()
                except OSError:
                    pass
                _cleanup()
            elif cmd == "run":
                try:
                    t0 = time.perf_counter()
                    new_manifest = _compute_repo_py_manifest(root)
                    changed_files = (
                        {fp for fp, st in new_manifest.items() if manifest.get(fp) != st}
                        | (set(manifest.keys()) - set(new_manifest.keys()))
                    )
                    evicted: list[str] = []
                    if changed_files:
                        evicted = _evict_changed_first_party_modules(root, manifest, new_manifest)
                        plan_cache.clear()
                        _close_all_subinterp_pools()
                        pep734_incompatible_keys.clear()
                        manifest = new_manifest

                    opts = _extract_run_options(root, req)
                    cache_key = (
                        tuple(opts["targets"]),
                        opts["keyword"] or "",
                        opts["markexpr"] or "",
                        opts["workers"],
                        tuple(opts["ignores"]),
                        tuple(opts["override_ini"]),
                        tuple(opts["warnings_f"]),
                        opts["shard"],
                        opts["resolved_seed"],
                        opts["llm"],
                        opts["llm_full_tb"],
                        opts["capture_locals"],
                        tuple(opts["probes"]),
                        tuple(opts["probe_vars"]),
                        opts["max_hits"],
                        opts["benchmark_disable"],
                        opts["benchmark_skip"],
                        opts["benchmark_only"],
                        opts["inline_snapshot_mode"] or "",
                        opts["has_empty_snapshot_call"],
                        opts["uses_inline_snapshot"],
                        opts["snapshot_update"],
                        opts["requested_backend"] == "spawn",
                    )
                    use_pep734 = (
                        _should_attempt_pep734(opts["requested_backend"])
                        and cache_key not in pep734_incompatible_keys
                    )

                    res: dict[str, Any] | None = None
                    plan_hit = False
                    fallback_reason: str | None = None

                    if use_pep734:
                        pool = subinterp_pools.get(cache_key)
                        plan_hit = pool is not None
                        if pool is None:
                            pool, col_err_resp, fb_err = SubInterpreterPlanPool.create_and_boot(
                                root=root,
                                targets=opts["targets"],
                                keyword=opts["keyword"],
                                markexpr=opts["markexpr"],
                                zero_assert_files=opts["zero_assert"],
                                n_workers=opts["workers"],
                                ignores=opts["ignores"],
                                override_ini=opts["override_ini"],
                                warnings_filters=opts["warnings_f"],
                                shard=opts["shard"],
                                randomly_seed=opts["resolved_seed"],
                                stateful_order_locked_files=opts["locked_files"],
                                benchmark_disable=opts["benchmark_disable"],
                                benchmark_skip=opts["benchmark_skip"],
                                benchmark_only=opts["benchmark_only"],
                                disable_direct_call=opts["disable_direct_call"],
                                inline_snapshot_mode=opts["inline_snapshot_mode"],
                                has_empty_snapshot_call=opts["has_empty_snapshot_call"],
                                uses_inline_snapshot=opts["uses_inline_snapshot"],
                                snapshot_update=opts["snapshot_update"],
                            )
                            if col_err_resp is not None:
                                res = col_err_resp
                            elif pool is None:
                                pep734_incompatible_keys.add(cache_key)
                                fallback_reason = fb_err

                        if res is None and pool is not None:
                            keep_warm = pool.can_reuse
                            res = pool.execute(
                                enable_cov=opts["enable_cov"],
                                finalize_and_close=not keep_warm,
                                process_exiting=False,
                                timeout_sec=opts["timeout_sec"],
                                track_dyn_reach=opts["track_dyn_reach"],
                                llm=opts["llm"],
                                llm_full_tb=opts["llm_full_tb"],
                                capture_locals=opts["capture_locals"],
                                probes=opts["probes"],
                                probe_vars=opts["probe_vars"],
                                max_hits=opts["max_hits"],
                                snapshot_update=opts["snapshot_update"],
                            )
                            if res.get("timed_out"):
                                subinterp_pools.pop(cache_key, None)
                            elif keep_warm:
                                subinterp_pools[cache_key] = pool
                            else:
                                subinterp_pools.pop(cache_key, None)

                    if res is None:
                        requested_backend = opts["requested_backend"]
                        use_spawn = _needs_spawn_backend(requested_backend)
                        mutating_snap = _is_mutating_inline_snapshot_mode(opts["inline_snapshot_mode"])
                        if use_spawn:
                            plan = _build_session_and_plan(
                                root=root,
                                targets=opts["targets"],
                                keyword=opts["keyword"],
                                markexpr=opts["markexpr"],
                                zero_assert_files=opts["zero_assert"],
                                n_workers=opts["workers"],
                                in_subinterpreter=False,
                                ignores=opts["ignores"],
                                override_ini=opts["override_ini"],
                                warnings_filters=opts["warnings_f"],
                                shard=opts["shard"],
                                randomly_seed=opts["resolved_seed"],
                                stateful_order_locked_files=opts["locked_files"],
                                benchmark_disable=opts["benchmark_disable"],
                                benchmark_skip=opts["benchmark_skip"],
                                benchmark_only=opts["benchmark_only"],
                                disable_direct_call=opts["disable_direct_call"],
                                allow_symbolic_groups=False,
                                inline_snapshot_mode=opts["inline_snapshot_mode"],
                                has_empty_snapshot_call=opts["has_empty_snapshot_call"],
                                uses_inline_snapshot=opts["uses_inline_snapshot"],
                                snapshot_update=opts["snapshot_update"],
                            )
                            res = _execute_plan_spawned(
                                root,
                                plan,
                                opts,
                                backend_label="spawn",
                            )
                        else:
                            backend_lbl = (
                                "cow-fork (pep734-fallback)"
                                if fallback_reason
                                else ("cow-fork (heki-isolated)" if requested_backend == "fork-heki" else "cow-fork")
                            )
                            plan = plan_cache.get(cache_key)
                            plan_hit = plan is not None
                            if plan is None:
                                plan = _build_session_and_plan(
                                    root=root,
                                    targets=opts["targets"],
                                    keyword=opts["keyword"],
                                    markexpr=opts["markexpr"],
                                    zero_assert_files=opts["zero_assert"],
                                    n_workers=opts["workers"],
                                    in_subinterpreter=False,
                                    ignores=opts["ignores"],
                                    override_ini=opts["override_ini"],
                                    warnings_filters=opts["warnings_f"],
                                    shard=opts["shard"],
                                    randomly_seed=opts["resolved_seed"],
                                    stateful_order_locked_files=opts["locked_files"],
                                    benchmark_disable=opts["benchmark_disable"],
                                    benchmark_skip=opts["benchmark_skip"],
                                    benchmark_only=opts["benchmark_only"],
                                    disable_direct_call=opts["disable_direct_call"],
                                    inline_snapshot_mode=opts["inline_snapshot_mode"],
                                    has_empty_snapshot_call=opts["has_empty_snapshot_call"],
                                    uses_inline_snapshot=opts["uses_inline_snapshot"],
                                    snapshot_update=opts["snapshot_update"],
                                )
                                if (
                                    not plan["collection_failed"]
                                    and not opts["probes"]
                                    and not opts["snapshot_update"]
                                    and not mutating_snap
                                ):
                                    plan_cache[cache_key] = plan
                            res = _execute_plan_forked(
                                root,
                                plan,
                                opts["workers"],
                                opts["enable_cov"],
                                backend_label=backend_lbl,
                                timeout_sec=opts["timeout_sec"],
                                track_dyn_reach=opts["track_dyn_reach"],
                                llm=opts["llm"],
                                llm_full_tb=opts["llm_full_tb"],
                                capture_locals=opts["capture_locals"],
                                probes=opts["probes"],
                                probe_vars=opts["probe_vars"],
                                max_hits=opts["max_hits"],
                                snapshot_update=opts["snapshot_update"],
                            )
                        if fallback_reason:
                            res["fallback_reason"] = fallback_reason

                    force_exit = bool(res.pop("_force_daemon_exit", False))
                    if plan_hit:
                        res["collect_ms"] = 0.0
                    res["plan_cache_hit"] = plan_hit
                    res["evicted_modules_count"] = len(evicted)
                    res["elapsed_ms"] = round((time.perf_counter() - t0) * 1000.0, 2)
                    _send_msg(conn, res)
                    if force_exit:
                        try:
                            srv.close()
                        except Exception:
                            pass
                        _unlink_cleanup()
                        os._exit(0)
                except Exception as exc:
                    _send_msg(conn, {"ok": False, "error": f"{exc}\n{traceback.format_exc()}"})
            else:
                _send_msg(conn, {"ok": False, "error": f"unknown cmd: {cmd}"})


def serve_daemon(sock_path: str, root_dir: str) -> None:
    t_boot0 = time.perf_counter()
    root = Path(root_dir).resolve()
    if os.path.exists(sock_path):
        os.unlink(sock_path)

    manifest = _prewarm_deps_only(root)
    boot_ms = round((time.perf_counter() - t_boot0) * 1000.0, 2)

    srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    srv.bind(sock_path)
    srv.listen(16)
    _serve_loop(srv, root, sock_path, boot_ms, manifest, auth_token=None)


def serve_daemon_tcp(endpoint_path: str, root_dir: str) -> None:
    t_boot0 = time.perf_counter()
    root = Path(root_dir).resolve()
    token = os.environ["RYJIN_RPC_TOKEN"]

    manifest = _prewarm_deps_only(root)
    boot_ms = round((time.perf_counter() - t_boot0) * 1000.0, 2)

    srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    srv.bind(("127.0.0.1", 0))
    srv.listen(16)
    port = srv.getsockname()[1]

    tmp_path = f"{endpoint_path}.tmp.{os.getpid()}"
    meta = {"host": "127.0.0.1", "port": port, "token": token, "pid": os.getpid()}
    with open(tmp_path, "w", encoding="utf-8") as f:
        json.dump(meta, f)
    try:
        os.chmod(tmp_path, 0o600)
    except OSError:
        pass
    os.replace(tmp_path, endpoint_path)
    _serve_loop(srv, root, endpoint_path, boot_ms, manifest, auth_token=token)


def run_cold_cli(root_dir: str, resp_path: str) -> None:
    t0 = time.perf_counter()
    root = Path(root_dir).resolve()
    req = json.loads(sys.stdin.read())
    try:
        opts = _extract_run_options(root, req)
        res: dict[str, Any] | None = None
        fallback_reason: str | None = None

        if _should_attempt_pep734(opts["requested_backend"]):
            pool, col_err_resp, fb_err = SubInterpreterPlanPool.create_and_boot(
                root=root,
                targets=opts["targets"],
                keyword=opts["keyword"],
                markexpr=opts["markexpr"],
                zero_assert_files=opts["zero_assert"],
                n_workers=opts["workers"],
                ignores=opts["ignores"],
                override_ini=opts["override_ini"],
                warnings_filters=opts["warnings_f"],
                shard=opts["shard"],
                randomly_seed=opts["resolved_seed"],
                stateful_order_locked_files=opts["locked_files"],
                benchmark_disable=opts["benchmark_disable"],
                benchmark_skip=opts["benchmark_skip"],
                benchmark_only=opts["benchmark_only"],
                disable_direct_call=opts["disable_direct_call"],
                inline_snapshot_mode=opts["inline_snapshot_mode"],
                has_empty_snapshot_call=opts["has_empty_snapshot_call"],
                uses_inline_snapshot=opts["uses_inline_snapshot"],
                snapshot_update=opts["snapshot_update"],
            )
            if col_err_resp is not None:
                res = col_err_resp
            elif pool is not None:
                res = pool.execute(
                    enable_cov=opts["enable_cov"],
                    finalize_and_close=True,
                    process_exiting=True,
                    timeout_sec=opts["timeout_sec"],
                    track_dyn_reach=opts["track_dyn_reach"],
                    llm=opts["llm"],
                    llm_full_tb=opts["llm_full_tb"],
                    capture_locals=opts["capture_locals"],
                    probes=opts["probes"],
                    probe_vars=opts["probe_vars"],
                    max_hits=opts["max_hits"],
                    snapshot_update=opts["snapshot_update"],
                )
            else:
                fallback_reason = fb_err

        if res is None:
            requested_backend = opts["requested_backend"]
            use_spawn = _needs_spawn_backend(requested_backend)
            backend_lbl = (
                "spawn"
                if use_spawn
                else (
                    "cow-fork (pep734-fallback)"
                    if fallback_reason
                    else ("cow-fork (heki-isolated)" if requested_backend == "fork-heki" else "cow-fork")
                )
            )
            plan = _build_session_and_plan(
                root=root,
                targets=opts["targets"],
                keyword=opts["keyword"],
                markexpr=opts["markexpr"],
                zero_assert_files=opts["zero_assert"],
                n_workers=opts["workers"],
                in_subinterpreter=False,
                ignores=opts["ignores"],
                override_ini=opts["override_ini"],
                warnings_filters=opts["warnings_f"],
                shard=opts["shard"],
                randomly_seed=opts["resolved_seed"],
                stateful_order_locked_files=opts["locked_files"],
                benchmark_disable=opts["benchmark_disable"],
                benchmark_skip=opts["benchmark_skip"],
                benchmark_only=opts["benchmark_only"],
                disable_direct_call=opts["disable_direct_call"],
                allow_symbolic_groups=not use_spawn,
                inline_snapshot_mode=opts["inline_snapshot_mode"],
                has_empty_snapshot_call=opts["has_empty_snapshot_call"],
                uses_inline_snapshot=opts["uses_inline_snapshot"],
                snapshot_update=opts["snapshot_update"],
            )
            if use_spawn:
                res = _execute_plan_spawned(root, plan, opts, backend_label="spawn")
            else:
                res = _execute_plan_forked(
                    root,
                    plan,
                    opts["workers"],
                    opts["enable_cov"],
                    backend_label=backend_lbl,
                    timeout_sec=opts["timeout_sec"],
                    track_dyn_reach=opts["track_dyn_reach"],
                    llm=opts["llm"],
                    llm_full_tb=opts["llm_full_tb"],
                    capture_locals=opts["capture_locals"],
                    probes=opts["probes"],
                    probe_vars=opts["probe_vars"],
                    max_hits=opts["max_hits"],
                    snapshot_update=opts["snapshot_update"],
                )
            if fallback_reason:
                res["fallback_reason"] = fallback_reason

        res.pop("_force_daemon_exit", None)
        res["plan_cache_hit"] = False
        res["elapsed_ms"] = round((time.perf_counter() - t0) * 1000.0, 2)
    except Exception as exc:
        res = {"ok": False, "error": f"{exc}\n{traceback.format_exc()}"}
    Path(resp_path).write_text(json.dumps(res, ensure_ascii=False))
    os._exit(0)


def _dap_recv(conn: socket.socket, buf: bytearray) -> dict[str, Any] | None:
    while True:
        sep_idx = buf.find(b"\r\n\r\n")
        if sep_idx != -1:
            break
        chunk = conn.recv(4096)
        if not chunk:
            return None
        buf.extend(chunk)
    header_bytes = bytes(buf[:sep_idx])
    del buf[: sep_idx + 4]
    content_length = 0
    for line in header_bytes.split(b"\r\n"):
        if line.lower().startswith(b"content-length:"):
            content_length = int(line.split(b":", 1)[1].strip())
            break
    while len(buf) < content_length:
        chunk = conn.recv(min(65536, content_length - len(buf)))
        if not chunk:
            return None
        buf.extend(chunk)
    body = bytes(buf[:content_length])
    del buf[:content_length]
    return json.loads(body.decode("utf-8"))


class DapDebugServer:
    """Standard Content-Length framed DAP server using `sys.monitoring.DEBUGGER_ID` (slot 0)."""

    def __init__(self, conn: socket.socket, root: Path, req_cfg: dict[str, Any]) -> None:
        self.conn = conn
        self.root = root
        self.root_real = os.path.realpath(str(root))
        self.req_cfg = req_cfg
        self.break_on_fail = bool(req_cfg.get("break_on_fail", False))
        self.breakpoints: dict[str, set[int]] = {}
        self.exception_filters: set[str] = set()
        self._bound_codes: dict[str, set[types.CodeType]] = {}
        self._all_bound: set[types.CodeType] = set()
        self._rel_cache: dict[str, str] = {}
        self._send_lock = threading.Lock()
        self._state_lock = threading.Lock()
        self._seq = 1
        self._pause_event = threading.Event()
        self._pause_event.set()
        self._paused_frames: list[Any] = []
        self._paused_thread_id = 1
        self._step_mode: str | None = None
        self._step_frame: Any = None
        self._disconnected = False
        self._var_refs: dict[int, Any] = {}
        self._next_var_ref = 1000
        self._mon: Any = None
        self._installed = False
        self._finder: _RyjinCodeMetaPathFinder | None = None
        self._test_thread: threading.Thread | None = None
        self._exit_code = 0

    def _realpath_cached(self, filename: str) -> str:
        cached = self._rel_cache.get(filename)
        if cached is not None:
            return cached
        real = _canonical_fs_key(filename)
        self._rel_cache[filename] = real
        return real

    def _send(self, msg: dict[str, Any]) -> None:
        with self._send_lock:
            msg["seq"] = self._seq
            self._seq += 1
            body = json.dumps(msg, ensure_ascii=False).encode("utf-8")
            frame = f"Content-Length: {len(body)}\r\n\r\n".encode("ascii") + body
            try:
                self.conn.sendall(frame)
            except OSError:
                pass

    def _respond(self, req: dict[str, Any], body: dict[str, Any] | None = None, success: bool = True, message: str | None = None) -> None:
        resp: dict[str, Any] = {
            "type": "response",
            "request_seq": req.get("seq", 0),
            "success": success,
            "command": req.get("command", ""),
        }
        if body is not None:
            resp["body"] = body
        if message is not None:
            resp["message"] = message
        self._send(resp)

    def _event(self, name: str, body: dict[str, Any] | None = None) -> None:
        ev: dict[str, Any] = {"type": "event", "event": name}
        if body is not None:
            ev["body"] = body
        self._send(ev)

    def install(self) -> None:
        mon = getattr(sys, "monitoring", None)
        if mon is None:
            return
        try:
            mon.use_tool_id(DEBUGGER_TOOL_ID, "ryjin_dap")
        except Exception:
            return
        self._mon = mon
        self._installed = True
        disable = mon.DISABLE

        def _on_line(code: types.CodeType, lineno: int) -> Any:
            if self._disconnected:
                try:
                    mon.set_local_events(DEBUGGER_TOOL_ID, code, 0)
                except Exception:
                    pass
                return disable
            real = self._realpath_cached(code.co_filename)
            with self._state_lock:
                bps = self.breakpoints.get(real)
                hit_bp = bps is not None and lineno in bps
                step_mode = self._step_mode
                step_frame = self._step_frame
            if not hit_bp and step_mode is None:
                return disable
            frame = sys._getframe(1)
            hit_step = False
            if step_mode == "next" and frame is step_frame:
                hit_step = True
            elif step_mode == "stepOut" and frame is step_frame:
                hit_step = True
            elif step_mode == "stepIn" and _is_first_party_file(code.co_filename, self.root_real):
                hit_step = True
            if hit_bp:
                self._pause_at_frame(frame, reason="breakpoint")
                return None
            if hit_step:
                self._pause_at_frame(frame, reason="step")
                return None
            return None

        mon.register_callback(DEBUGGER_TOOL_ID, mon.events.LINE, _on_line)
        self._finder = _RyjinCodeMetaPathFinder(self.bind_module)
        sys.meta_path.insert(0, self._finder)

    def uninstall(self) -> None:
        if self._finder is not None:
            try:
                sys.meta_path.remove(self._finder)
            except ValueError:
                pass
            self._finder = None
        if not self._installed or self._mon is None:
            return
        mon = self._mon
        for co in list(self._all_bound):
            try:
                mon.set_local_events(DEBUGGER_TOOL_ID, co, 0)
            except Exception:
                pass
        self._all_bound.clear()
        self._bound_codes.clear()
        try:
            mon.register_callback(DEBUGGER_TOOL_ID, mon.events.LINE, None)
            mon.free_tool_id(DEBUGGER_TOOL_ID)
        except Exception:
            pass
        self._installed = False
        self._mon = None

    def _set_file_breakpoints(self, raw_path: str, lines: set[int]) -> None:
        p = Path(raw_path)
        if not p.is_absolute():
            p = self.root / p
        real = _canonical_fs_key(str(p))
        with self._state_lock:
            old_codes = self._bound_codes.pop(real, set())
            if self._mon is not None:
                for co in old_codes:
                    try:
                        self._mon.set_local_events(DEBUGGER_TOOL_ID, co, 0)
                    except Exception:
                        pass
                    self._all_bound.discard(co)
            if lines:
                self.breakpoints[real] = set(lines)
            else:
                self.breakpoints.pop(real, None)
        self.scan_loaded_modules(target_real=real)

    def bind_module(self, mod: Any, target_real: str | None = None) -> None:
        if not self._installed or self._mon is None or mod is None:
            return
        mod_file = getattr(mod, "__file__", None)
        if not mod_file:
            return
        real = self._realpath_cached(mod_file)
        if target_real is not None and real != target_real:
            return
        with self._state_lock:
            bp_lines = self.breakpoints.get(real)
        if not bp_lines:
            return
        codes = _iter_module_codes(mod)
        for co in codes:
            if any(_code_contains_line(co, ln) for ln in bp_lines):
                with self._state_lock:
                    self._bound_codes.setdefault(real, set()).add(co)
                    self._all_bound.add(co)
                try:
                    self._mon.set_local_events(DEBUGGER_TOOL_ID, co, self._mon.events.LINE)
                except Exception:
                    pass

    def scan_loaded_modules(self, target_real: str | None = None) -> None:
        for mod in list(sys.modules.values()):
            self.bind_module(mod, target_real=target_real)

    def _enable_step_codes(self, mode: str) -> None:
        if not self._installed or self._mon is None:
            return
        if mode == "next" and self._paused_frames:
            co = self._paused_frames[0].f_code
            self._all_bound.add(co)
            try:
                self._mon.set_local_events(DEBUGGER_TOOL_ID, co, self._mon.events.LINE)
            except Exception:
                pass
        elif mode == "stepOut" and len(self._paused_frames) > 1:
            co = self._paused_frames[1].f_code
            self._all_bound.add(co)
            try:
                self._mon.set_local_events(DEBUGGER_TOOL_ID, co, self._mon.events.LINE)
            except Exception:
                pass
        elif mode == "stepIn":
            for mod in list(sys.modules.values()):
                mf = getattr(mod, "__file__", None)
                if mf and _is_first_party_file(mf, self.root_real):
                    for co in _iter_module_codes(mod):
                        self._all_bound.add(co)
                        try:
                            self._mon.set_local_events(DEBUGGER_TOOL_ID, co, self._mon.events.LINE)
                        except Exception:
                            pass
        try:
            self._mon.restart_events()
        except Exception:
            pass

    def _pause_at_frame(self, frame: Any, reason: str, text: str | None = None) -> None:
        if self._disconnected or frame is None:
            return
        frames: list[Any] = []
        cur = frame
        while cur is not None and len(frames) < 32:
            frames.append(cur)
            cur = cur.f_back
        with self._state_lock:
            self._paused_frames = frames
            self._paused_thread_id = threading.get_ident()
            self._var_refs.clear()
            self._step_mode = None
            self._step_frame = None
            self._pause_event.clear()
        body: dict[str, Any] = {
            "reason": reason,
            "threadId": self._paused_thread_id,
            "allThreadsStopped": True,
        }
        if text:
            body["text"] = text[:240]
        self._event("stopped", body)
        self._pause_event.wait()

    def on_exception_interact(self, _node: Any, call: Any, report: Any) -> None:
        if self._disconnected or not report.failed:
            return
        if not (self.break_on_fail or "raised" in self.exception_filters or "uncaught" in self.exception_filters):
            return
        excinfo = getattr(call, "excinfo", None)
        if excinfo is None:
            return
        exc_val = excinfo.value
        tb = getattr(exc_val, "__traceback__", None)
        if not isinstance(tb, types.TracebackType):
            return
        deepest = None
        cur = tb
        while cur is not None:
            if _is_first_party_file(cur.tb_frame.f_code.co_filename, self.root_real):
                deepest = cur.tb_frame
            cur = cur.tb_next
        if deepest is not None:
            self._pause_at_frame(deepest, reason="exception", text=str(exc_val))

    def _alloc_var_ref(self, obj: Any) -> int:
        ref = self._next_var_ref
        self._next_var_ref += 1
        self._var_refs[ref] = obj
        return ref

    def _run_tests(self) -> None:
        try:
            opts = _extract_run_options(self.root, self.req_cfg)
            plan = _build_session_and_plan(
                root=self.root,
                targets=opts["targets"],
                keyword=opts["keyword"],
                markexpr=opts["markexpr"],
                zero_assert_files=opts["zero_assert"],
                n_workers=1,
                in_subinterpreter=False,
                ignores=opts["ignores"],
                override_ini=opts["override_ini"],
                warnings_filters=opts["warnings_f"],
                shard=opts["shard"],
                randomly_seed=opts["resolved_seed"],
                stateful_order_locked_files=opts["locked_files"],
                benchmark_disable=opts["benchmark_disable"],
                benchmark_skip=opts["benchmark_skip"],
                benchmark_only=opts["benchmark_only"],
                disable_direct_call=True,
            )
            self.scan_loaded_modules()
            if plan["collection_failed"]:
                self._exit_code = 1
                cfg = plan["cfg"]
                sess = plan["sess"]
                tr = cfg.pluginmanager.get_plugin("terminalreporter")
                if tr is not None:
                    cfg.pluginmanager.unregister(tr)
                cfg.hook.pytest_sessionfinish(session=sess, exitstatus=1)
                cfg._ensure_unconfigure()
                return

            cfg = plan["cfg"]
            tr = cfg.pluginmanager.get_plugin("terminalreporter")
            if tr is not None:
                cfg.pluginmanager.unregister(tr)
            units = plan["units"]

            class _LocalQueue:
                def __init__(self, items: list[int]) -> None:
                    self._it = iter(items)

                def get(self) -> int:
                    return next(self._it, -1)

            part = _execute_shard_in_current_subinterp(
                plan=plan,
                root=self.root,
                wid=0,
                work_q=_LocalQueue(list(range(len(units))) + [-1]),
                enable_cov=opts["enable_cov"],
                finalize_session=True,
                track_dyn_reach=opts["track_dyn_reach"],
                llm=opts["llm"],
                llm_full_tb=opts["llm_full_tb"],
                capture_locals=opts["capture_locals"],
                probes=opts["probes"],
                probe_vars=opts["probe_vars"],
                max_hits=opts["max_hits"],
                on_exception=self.on_exception_interact,
            )
            self._exit_code = 1 if part["failures"] else 0
        except Exception as exc:
            self._exit_code = 1
            self._event("output", {"category": "stderr", "output": f"{exc}\n{traceback.format_exc()}"})
        finally:
            if not self._disconnected:
                self._event("exited", {"exitCode": self._exit_code})
                self._event("terminated")

    def serve(self) -> int:
        self.install()
        buf = bytearray()
        try:
            while True:
                msg = _dap_recv(self.conn, buf)
                if msg is None:
                    break
                cmd = msg.get("command", "")
                args = msg.get("arguments") or {}
                if cmd == "initialize":
                    self._respond(
                        msg,
                        {
                            "supportsConfigurationDoneRequest": True,
                            "supportsEvaluateForHovers": True,
                            "supportsTerminateRequest": True,
                        },
                    )
                    self._event("initialized")
                elif cmd in ("launch", "attach"):
                    self._respond(msg, {})
                elif cmd == "setBreakpoints":
                    source_path = str((args.get("source") or {}).get("path") or "")
                    req_bps = args.get("breakpoints") or []
                    lines = {int(bp["line"]) for bp in req_bps if "line" in bp}
                    if source_path:
                        self._set_file_breakpoints(source_path, lines)
                    verified = [{"verified": True, "line": int(bp["line"])} for bp in req_bps if "line" in bp]
                    self._respond(msg, {"breakpoints": verified})
                elif cmd == "setExceptionBreakpoints":
                    self.exception_filters = {str(f) for f in (args.get("filters") or [])}
                    self._respond(msg, {})
                elif cmd == "configurationDone":
                    self._respond(msg, {})
                    if self._test_thread is None:
                        self._test_thread = threading.Thread(target=self._run_tests, daemon=True)
                        self._test_thread.start()
                elif cmd == "threads":
                    self._respond(msg, {"threads": [{"id": self._paused_thread_id or 1, "name": "ryjin-main"}]})
                elif cmd == "stackTrace":
                    start = int(args.get("startFrame", 0))
                    levels = int(args.get("levels", 0))
                    with self._state_lock:
                        frames = list(self._paused_frames)
                    slice_frames = frames[start : (start + levels if levels > 0 else None)]
                    sf_out = []
                    for offset, fr in enumerate(slice_frames):
                        fn = fr.f_code.co_filename
                        sf_out.append({
                            "id": start + offset,
                            "name": fr.f_code.co_name,
                            "source": {"name": os.path.basename(fn), "path": fn},
                            "line": fr.f_lineno,
                            "column": 1,
                        })
                    self._respond(msg, {"stackFrames": sf_out, "totalFrames": len(frames)})
                elif cmd == "scopes":
                    fid = int(args.get("frameId", 0))
                    with self._state_lock:
                        fr = self._paused_frames[fid] if 0 <= fid < len(self._paused_frames) else None
                        ref = self._alloc_var_ref(dict(fr.f_locals) if fr is not None else {})
                    self._respond(msg, {"scopes": [{"name": "Locals", "variablesReference": ref, "expensive": False}]})
                elif cmd == "variables":
                    ref = int(args.get("variablesReference", 0))
                    with self._state_lock:
                        container = self._var_refs.get(ref)
                    vars_out = []
                    if isinstance(container, dict):
                        for k, v in list(container.items())[:100]:
                            ks = str(k)
                            if ks.startswith("__") or ks.startswith("@py_") or isinstance(v, types.ModuleType):
                                continue
                            child_ref = 0
                            if isinstance(v, (dict, list, tuple)):
                                with self._state_lock:
                                    child_ref = self._alloc_var_ref(v)
                            s = repr(v)
                            if len(s) > 240:
                                s = s[:237] + "..."
                            vars_out.append({
                                "name": ks,
                                "value": s,
                                "type": type(v).__name__,
                                "variablesReference": child_ref,
                            })
                    elif isinstance(container, (list, tuple)):
                        for idx_v, v in enumerate(container[:100]):
                            child_ref = 0
                            if isinstance(v, (dict, list, tuple)):
                                with self._state_lock:
                                    child_ref = self._alloc_var_ref(v)
                            s = repr(v)
                            if len(s) > 240:
                                s = s[:237] + "..."
                            vars_out.append({
                                "name": f"[{idx_v}]",
                                "value": s,
                                "type": type(v).__name__,
                                "variablesReference": child_ref,
                            })
                    self._respond(msg, {"variables": vars_out})
                elif cmd == "evaluate":
                    expr = str(args.get("expression") or "")
                    fid = int(args.get("frameId", 0))
                    with self._state_lock:
                        fr = self._paused_frames[fid] if 0 <= fid < len(self._paused_frames) else None
                    if fr is None or not expr:
                        self._respond(msg, {"result": "", "variablesReference": 0})
                    else:
                        try:
                            val = eval(expr, fr.f_globals, fr.f_locals)
                            s = repr(val)
                            if len(s) > 240:
                                s = s[:237] + "..."
                            self._respond(msg, {"result": s, "type": type(val).__name__, "variablesReference": 0})
                        except Exception as exc:
                            self._respond(msg, {"result": f"<error: {exc}>", "variablesReference": 0})
                elif cmd == "continue":
                    with self._state_lock:
                        self._step_mode = None
                        self._step_frame = None
                        self._paused_frames.clear()
                    self._pause_event.set()
                    self._respond(msg, {"allThreadsContinued": True})
                elif cmd in ("next", "stepIn", "stepOut"):
                    with self._state_lock:
                        self._step_mode = cmd
                        if cmd == "next" and self._paused_frames:
                            self._step_frame = self._paused_frames[0]
                        elif cmd == "stepOut" and len(self._paused_frames) > 1:
                            self._step_frame = self._paused_frames[1]
                        else:
                            self._step_frame = None
                    self._enable_step_codes(cmd)
                    self._pause_event.set()
                    self._respond(msg, {})
                elif cmd in ("disconnect", "terminate"):
                    self._disconnected = True
                    with self._state_lock:
                        self._step_mode = None
                        self._step_frame = None
                    self._pause_event.set()
                    self._respond(msg, {})
                    break
                else:
                    self._respond(msg, {})
        finally:
            self._disconnected = True
            self._pause_event.set()
            if self._test_thread is not None:
                self._test_thread.join(timeout=3.0)
            self.uninstall()
        return self._exit_code


def run_dap_cli(addr: str, root_dir: str) -> None:
    root = Path(root_dir).resolve()
    req_cfg = json.loads(os.environ.get("RYJIN_DAP_REQUEST", "{}"))
    if ":" in addr:
        host, port_s = addr.rsplit(":", 1)
        host = host.strip("[]") or "127.0.0.1"
        port = int(port_s)
    else:
        host, port = "127.0.0.1", int(addr)

    srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    srv.bind((host, port))
    srv.listen(1)
    actual_host, actual_port = srv.getsockname()[:2]
    print(f"ryjin dap: listening on {actual_host}:{actual_port}", flush=True)
    try:
        conn, _ = srv.accept()
        with conn:
            server = DapDebugServer(conn, root, req_cfg)
            code = server.serve()
    finally:
        try:
            srv.close()
        except Exception:
            pass
    os._exit(code)


if __name__ == "__main__":
    if len(sys.argv) >= 5 and sys.argv[1] == "--spawn-worker":
        run_spawn_worker_cli(sys.argv[2], sys.argv[3], sys.argv[4])
    elif len(sys.argv) >= 4 and sys.argv[1] == "--cold":
        run_cold_cli(sys.argv[2], sys.argv[3])
    elif len(sys.argv) >= 4 and sys.argv[1] == "--tcp":
        serve_daemon_tcp(sys.argv[2], sys.argv[3])
    elif len(sys.argv) >= 4 and sys.argv[1] == "--dap":
        run_dap_cli(sys.argv[2], sys.argv[3])
    else:
        serve_daemon(sys.argv[1], sys.argv[2])
