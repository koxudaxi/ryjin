"""Ryjin worker host for parallel pytest execution.

Supports a Python 3.14+ sub-interpreter backend (`concurrent.interpreters`) with automatic
fallback to a copy-on-write fork backend (or in-process serial execution when forking is
unavailable), plus authenticated loopback TCP IPC, hard timeouts, deterministic LPT sharding,
subprocess coverage/reachability spooling, compact failure/locals reporting, one-shot
`sys.monitoring` probes, and a built-in DAP debug server.
"""

from __future__ import annotations

import argparse
import ast
import asyncio
import atexit
import builtins
import configparser
import contextlib
import contextvars
import ctypes
import dis
import fnmatch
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
import math
import mmap
import os
import pickle
import platform
import queue
import random
import re
import secrets
import select
import shutil
import signal
import socket
import stat
import struct
import subprocess
import sys
import sysconfig
import tempfile
import threading
import warnings
import time
import traceback
import types
import uuid
from pathlib import Path
from typing import Any

# Disjoint `sys.monitoring` tool slots (never overlap across features).
DEBUGGER_TOOL_ID = 0


def _file_mutates_session_fixtures(
    path: Path, session_names: set[str], cache: dict[tuple[str, frozenset[str]], bool]
) -> bool:
    """Return True when a test file assigns to attributes or subscripts of a session fixture."""
    if not session_names:
        return False
    key = (str(path), frozenset(session_names))
    cached = cache.get(key)
    if cached is not None:
        return cached
    mutates = False
    try:
        src = path.read_text(encoding="utf-8", errors="ignore")
        if any(name in src for name in session_names):
            tree = ast.parse(src)

            def _root_id(node: ast.AST) -> str | None:
                cur = node
                while isinstance(cur, (ast.Attribute, ast.Subscript)):
                    cur = cur.value
                return cur.id if isinstance(cur, ast.Name) else None

            def _target_mutates(node: ast.AST) -> bool:
                if isinstance(node, (ast.Attribute, ast.Subscript)):
                    rid = _root_id(node)
                    return rid is not None and rid in session_names
                if isinstance(node, (ast.Tuple, ast.List)):
                    return any(_target_mutates(e) for e in node.elts)
                if isinstance(node, ast.Starred):
                    return _target_mutates(node.value)
                return False

            for node in ast.walk(tree):
                if isinstance(node, ast.Assign):
                    if any(_target_mutates(t) for t in node.targets):
                        mutates = True
                        break
                elif isinstance(node, ast.AugAssign):
                    if _target_mutates(node.target):
                        mutates = True
                        break
                elif isinstance(node, ast.AnnAssign) and node.value is not None:
                    if _target_mutates(node.target):
                        mutates = True
                        break
                elif isinstance(node, ast.Delete):
                    if any(_target_mutates(t) for t in node.targets):
                        mutates = True
                        break
    except Exception:
        mutates = False
    cache[key] = mutates
    return mutates


def _is_unraisable_warning_exc(exc: BaseException) -> bool:
    if isinstance(exc, ResourceWarning):
        return True
    try:
        import pytest as _pt

        uw = getattr(_pt, "PytestUnraisableExceptionWarning", None)
        if uw is not None and isinstance(exc, uw):
            return True
    except Exception:
        pass
    if type(exc).__name__ == "PytestUnraisableExceptionWarning":
        return True
    eg_cls = getattr(builtins, "BaseExceptionGroup", None)
    if eg_cls is not None and isinstance(exc, eg_cls) and getattr(exc, "exceptions", ()):
        return all(_is_unraisable_warning_exc(sub) for sub in exc.exceptions)
    return False


def _safe_unconfigure(cfg: Any) -> None:
    """Unconfigure pytest without letting GC-triggered unraisable warnings crash workers."""
    try:
        cfg._ensure_unconfigure()
    except BaseException as exc:
        if type(exc) is KeyboardInterrupt or isinstance(exc, SystemExit):
            raise
        if not _is_unraisable_warning_exc(exc):
            raise


def _raise_nofile_soft_limit(min_target: int = 65536) -> None:
    """Raise POSIX `RLIMIT_NOFILE` soft limit to avoid EMFILE under high worker counts."""
    try:
        import resource as _resource
    except ImportError:
        return
    if not hasattr(_resource, "RLIMIT_NOFILE"):
        return
    try:
        soft, hard = _resource.getrlimit(_resource.RLIMIT_NOFILE)
    except (OSError, ValueError):
        return
    if soft == _resource.RLIM_INFINITY or soft >= min_target:
        return
    candidates = [min_target]
    if min_target > 10240:
        candidates.append(10240)
    for target in candidates:
        desired = target if hard == _resource.RLIM_INFINITY else min(target, hard)
        if desired <= soft:
            continue
        try:
            _resource.setrlimit(_resource.RLIMIT_NOFILE, (desired, hard))
            return
        except (OSError, ValueError):
            continue
PROBE_TOOL_ID = 3
COVERAGE_TOOL_ID = getattr(getattr(sys, "monitoring", None), "COVERAGE_ID", 1)

_CAMEL_SPLIT_RE = re.compile(r"(?<=[a-z0-9])(?=[A-Z])|(?<=[A-Z])(?=[A-Z][a-z])")
_NON_ALNUM_RE = re.compile(r"[^A-Za-z0-9]+")
_SECRET_SINGLE_TOKENS = frozenset({
    "token",
    "secret",
    "password",
    "passwd",
    "pwd",
    "apikey",
    "credential",
    "credentials",
    "bearer",
    "authorization",
    "dsn",
    "cookie",
})
_SECRET_BIGRAM_TOKENS = frozenset({
    ("api", "key"),
    ("secret", "key"),
    ("private", "key"),
    ("access", "key"),
    ("auth", "token"),
    ("client", "secret"),
    ("conn", "str"),
    ("connection", "string"),
    ("database", "url"),
    ("user", "pwd"),
    ("db", "pwd"),
    ("admin", "pwd"),
    ("login", "pwd"),
    ("auth", "pwd"),
})
_NON_SECRET_ENV_KEYS = frozenset({
    "PWD",
    "OLDPWD",
    "HOME",
    "PATH",
    "SHELL",
    "USER",
    "LOGNAME",
    "TMPDIR",
    "TEMP",
    "TMP",
    "VIRTUAL_ENV",
    "CONDA_PREFIX",
    "PYTHONPATH",
    "CARGO_HOME",
    "RUSTUP_HOME",
})
_SECRET_VALUE_PATTERNS: tuple[tuple[re.Pattern[str], str], ...] = (
    (re.compile(r"://[^/@\s]+:[^/@\s]+@"), "://[REDACTED]@"),
    (re.compile(r"Bearer\s+[A-Za-z0-9._~+/-]+=*"), "Bearer [REDACTED]"),
    (re.compile(r"Basic\s+[A-Za-z0-9+/]{8,}={0,2}"), "Basic [REDACTED]"),
    (re.compile(r"sk-[A-Za-z0-9_-]{16,}"), "[REDACTED]"),
    (re.compile(r"gh[pousr]_[A-Za-z0-9]{16,}"), "[REDACTED]"),
    (re.compile(r"AKIA[0-9A-Z]{16}"), "[REDACTED]"),
    (
        re.compile(r"eyJ[A-Za-z0-9_-]{8,}\.eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}"),
        "[REDACTED]",
    ),
)


def _is_secret_name(name: str) -> bool:
    if not name:
        return False
    if str(name).strip().upper() in ("PWD", "OLDPWD"):
        return False
    segs: list[str] = []
    for chunk in _NON_ALNUM_RE.split(str(name)):
        if not chunk:
            continue
        for part in _CAMEL_SPLIT_RE.split(chunk):
            if part:
                segs.append(part.lower())
    if not segs:
        return False
    for seg in segs:
        if seg in _SECRET_SINGLE_TOKENS:
            return True
    for i in range(len(segs) - 1):
        if (segs[i], segs[i + 1]) in _SECRET_BIGRAM_TOKENS:
            return True
    return False


def _record_secret_val(val: Any, out: set[str]) -> None:
    if isinstance(val, str):
        if len(val) >= 6:
            out.add(val)
    elif isinstance(val, (bytes, bytearray)):
        if len(val) >= 6:
            try:
                dec = bytes(val).decode("utf-8", "ignore")
                if len(dec) >= 6:
                    out.add(dec)
            except Exception:
                pass


def _collect_env_secret_values() -> set[str]:
    vals: set[str] = set()
    for k, v in os.environ.items():
        if k in _NON_SECRET_ENV_KEYS:
            continue
        if _is_secret_name(k):
            _record_secret_val(v, vals)
    return vals


def _collect_frame_secret_values(frame: Any, out: set[str]) -> None:
    if frame is None:
        return
    try:
        items = list(frame.f_locals.items())
    except Exception:
        return
    for k, v in items:
        if k.startswith("__") or k.startswith("@py_") or isinstance(v, types.ModuleType):
            continue
        if _is_secret_name(k):
            _record_secret_val(v, out)
        elif isinstance(v, dict):
            for dk, dv in list(v.items())[:24]:
                if _is_secret_name(str(dk)):
                    _record_secret_val(dv, out)


def _collect_tb_secret_values(tb: Any, root_real: str) -> set[str]:
    out: set[str] = set()
    cur = tb
    try:
        while cur is not None:
            fr = cur.tb_frame
            if _is_first_party_file(fr.f_code.co_filename, root_real):
                _collect_frame_secret_values(fr, out)
            cur = cur.tb_next
    finally:
        cur = None
    return out


def _collect_exc_secret_values(exc: BaseException, root_real: str) -> set[str]:
    out: set[str] = set()
    seen: set[int] = set()
    cur: BaseException | None = exc
    while cur is not None and id(cur) not in seen:
        seen.add(id(cur))
        tb = getattr(cur, "__traceback__", None)
        if tb is not None:
            out.update(_collect_tb_secret_values(tb, root_real))
        nxt = getattr(cur, "__cause__", None) or getattr(cur, "__context__", None)
        cur = nxt if isinstance(nxt, BaseException) else None
    return out


def _pytest_exit_code(exc: BaseException) -> int:
    rc = getattr(exc, "returncode", None)
    if rc is not None:
        try:
            return int(rc)
        except (TypeError, ValueError):
            pass
    return 2


def _scrub_secrets_in_text(text: str, extra_secrets: set[str] | None = None) -> str:
    if not text:
        return text
    secrets_all = _collect_env_secret_values()
    if extra_secrets:
        secrets_all.update(extra_secrets)
    if secrets_all:
        ordered = sorted((s for s in secrets_all if isinstance(s, str) and len(s) >= 6), key=len, reverse=True)
        for sec in ordered:
            if sec in text:
                text = text.replace(sec, "[REDACTED]")
            rep_inner = repr(sec)[1:-1]
            if rep_inner != sec and len(rep_inner) >= 6 and rep_inner in text:
                text = text.replace(rep_inner, "[REDACTED]")
    for pat, repl in _SECRET_VALUE_PATTERNS:
        text = pat.sub(repl, text)
    return text


def _scrub_locals_dict(
    locs: dict[str, dict[str, str]] | None,
    extra_secrets: set[str] | None = None,
) -> dict[str, dict[str, str]] | None:
    if not locs:
        return locs
    for entry in locs.values():
        val = entry.get("value")
        if isinstance(val, str) and val != "[REDACTED]":
            entry["value"] = _scrub_secrets_in_text(val, extra_secrets)
    return locs


def _scrub_failure_entry(
    entry: dict[str, Any],
    extra_secrets: set[str] | None = None,
) -> dict[str, Any]:
    for field in ("longrepr", "msg"):
        val = entry.get(field)
        if isinstance(val, str) and val:
            entry[field] = _scrub_secrets_in_text(val, extra_secrets)
    if isinstance(entry.get("locals"), dict):
        _scrub_locals_dict(entry["locals"], extra_secrets)
    return entry


_IMPORT_NAME_FROM_PATH_RE = re.compile(r"cannot import name '[^']+' from '([^']+)' \(([^)]+)\)")
_IMPORT_NAME_FROM_RE = re.compile(r"cannot import name '[^']+' from '([^']+)'")
_MOD_NO_ATTR_RE = re.compile(r"module '([^']+)' has no attribute '[^']+'")


def _module_resolves_inside_root(mod_name: str, root_real: str) -> bool:
    if not mod_name:
        return False
    mod = sys.modules.get(mod_name)
    if mod is not None:
        mfile = getattr(mod, "__file__", None)
        if isinstance(mfile, str) and _is_first_party_file(mfile, root_real):
            return True
        mpaths = getattr(mod, "__path__", None)
        if mpaths:
            for mp in mpaths:
                if isinstance(mp, str) and _is_first_party_file(os.path.join(mp, "__init__.py"), root_real):
                    return True
    try:
        spec = importlib.util.find_spec(mod_name)
    except Exception:
        spec = None
    if spec is not None:
        if isinstance(spec.origin, str) and spec.origin not in ("built-in", "frozen"):
            if _is_first_party_file(spec.origin, root_real):
                return True
        if spec.submodule_search_locations:
            for loc in spec.submodule_search_locations:
                if isinstance(loc, str) and _is_first_party_file(os.path.join(loc, "__init__.py"), root_real):
                    return True
    return False


def _is_first_party_missing_symbol(
    exc_type: Any,
    exc_val: Any,
    raw_txt: str,
    root_real: str,
) -> bool:
    exc_name = getattr(exc_type, "__name__", str(exc_type or ""))
    if (isinstance(exc_type, type) and issubclass(exc_type, ModuleNotFoundError)) or exc_name == "ModuleNotFoundError":
        return False
    if isinstance(exc_val, ModuleNotFoundError):
        return False

    if (isinstance(exc_type, type) and issubclass(exc_type, ImportError)) or exc_name == "ImportError":
        msg = str(exc_val) if exc_val is not None else ""
        combined = f"{msg}\n{raw_txt}"
        if "cannot import name" not in combined:
            return False
        epath = getattr(exc_val, "path", None) if exc_val is not None else None
        if isinstance(epath, str) and _is_first_party_file(epath, root_real):
            return True
        ename = getattr(exc_val, "name", None) if exc_val is not None else None
        if isinstance(ename, str) and _module_resolves_inside_root(ename, root_real):
            return True
        m_p = _IMPORT_NAME_FROM_PATH_RE.search(combined)
        if m_p is not None:
            if _is_first_party_file(m_p.group(2), root_real) or _module_resolves_inside_root(m_p.group(1), root_real):
                return True
        m_n = _IMPORT_NAME_FROM_RE.search(combined)
        if m_n is not None and _module_resolves_inside_root(m_n.group(1), root_real):
            return True
        return False

    if (isinstance(exc_type, type) and issubclass(exc_type, AttributeError)) or exc_name == "AttributeError":
        obj = getattr(exc_val, "obj", None) if exc_val is not None else None
        if isinstance(obj, types.ModuleType):
            mfile = getattr(obj, "__file__", None)
            if isinstance(mfile, str) and _is_first_party_file(mfile, root_real):
                return True
            mname = getattr(obj, "__name__", "")
            if mname and _module_resolves_inside_root(mname, root_real):
                return True
        elif obj is not None:
            mod_name = getattr(obj, "__module__", None) or getattr(type(obj), "__module__", None)
            if isinstance(mod_name, str) and _module_resolves_inside_root(mod_name, root_real):
                return True
        combined = f"{exc_val or ''}\n{raw_txt}"
        m_attr = _MOD_NO_ATTR_RE.search(combined)
        if m_attr is not None and _module_resolves_inside_root(m_attr.group(1), root_real):
            return True
        return False

    return False
_EXCLUDED_PATH_PARTS = frozenset({".venv", "venv", "site-packages", "_pytest", "pluggy"})
def _strip_win_verbatim_path(path_str: str) -> str:
    if os.name == "nt":
        if path_str.startswith("\\\\?\\UNC\\"):
            return "\\\\" + path_str[8:]
        if path_str.startswith("\\\\?\\"):
            return path_str[4:]
    return path_str


def _canonical_fs_key(path_str: str) -> str:
    real = _strip_win_verbatim_path(os.path.realpath(path_str))
    if os.name == "nt":
        real = os.path.normcase(real)
    return real


_HOST_FILE_REAL = _canonical_fs_key(__file__)
_INTERNAL_PLUGIN_TOKEN = object()
# Captured before any internal suppression so caller opt-out is preserved.
_INITIAL_DISABLE_PLUGIN_AUTOLOAD = bool(os.environ.get("PYTEST_DISABLE_PLUGIN_AUTOLOAD"))


def _canonical_with_tail(path_str: str) -> str:
    cur = os.path.abspath(path_str)
    tail: list[str] = []
    while True:
        if os.path.lexists(cur):
            real = _canonical_fs_key(cur)
            if tail:
                return os.path.normpath(os.path.join(real, *reversed(tail)))
            return real
        parent, name = os.path.split(cur)
        if not name or parent == cur:
            return _canonical_fs_key(path_str)
        tail.append(name)
        cur = parent


def _validate_basetemp_dir(root: Path, basetemp: str) -> None:
    if not basetemp or not str(basetemp).strip():
        raise ValueError(
            "basetemp must not be empty, the current working directory or any parent directory of it"
        )
    if os.path.lexists(basetemp) and (os.path.islink(basetemp) or not os.path.isdir(basetemp)):
        raise ValueError(
            f"basetemp {basetemp!r} exists and is not a directory"
        )
    bt_real = _canonical_with_tail(basetemp)
    for base in (str(root), os.getcwd()):
        base_real = _canonical_with_tail(base)
        sep = os.sep
        base_norm = base_real.rstrip(sep) if base_real != sep else base_real
        bt_norm = bt_real.rstrip(sep) if bt_real != sep else bt_real
        if bt_norm == base_norm or base_norm.startswith(bt_norm if bt_norm.endswith(sep) else bt_norm + sep):
            raise ValueError(
                f"basetemp {basetemp!r} must not be empty, the current working directory or any parent directory of it"
            )


def _normalize_rel_posix(path_str: str, root_real: str) -> str:
    if not path_str:
        return ""
    if not os.path.isabs(path_str):
        norm = path_str.replace("\\", "/")
        while norm.startswith("./"):
            norm = norm[2:]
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


_ACTIVE_PYTHON_FILES: tuple[str, ...] = ("test_*.py", "*_test.py")
_COLLECTED_TEST_RELS: set[str] = set()


def _is_test_rel_path(rel_posix: str) -> bool:
    if rel_posix in _COLLECTED_TEST_RELS:
        return True
    parts = rel_posix.split("/")
    fname = parts[-1]
    return (
        fname == "conftest.py"
        or (fname.startswith("test_") and fname.endswith(".py"))
        or fname.endswith("_test.py")
        or any(p in ("tests", "testing") for p in parts[:-1])
    )


def _is_project_code_rel(rel_posix: str) -> bool:
    return bool(rel_posix) and not _is_excluded_rel_parts(rel_posix) and not _is_test_rel_path(rel_posix)


def _tb_hits_project_code(tb: types.TracebackType | None, root_real: str) -> bool:
    root_key = _canonical_fs_key(root_real)
    prefix = root_key if root_key.endswith(os.sep) else root_key + os.sep
    cur = tb
    while cur is not None:
        fn = cur.tb_frame.f_code.co_filename
        if fn and not fn.startswith("<"):
            real = _canonical_fs_key(fn)
            if real != _HOST_FILE_REAL and real.startswith(prefix):
                rel = real[len(prefix) :].replace("\\", "/")
                if _is_project_code_rel(rel):
                    return True
        cur = cur.tb_next
    return False


_EXC_TYPE_LINE_RE = re.compile(r"^E\s+([A-Za-z_][A-Za-z0-9_.]*)\s*(?::|$)", re.MULTILINE)


def _extract_exc_type_from_report(report: Any, raw_txt: str, stage: str) -> str:
    longrepr = getattr(report, "longrepr", None)
    crash = getattr(longrepr, "reprcrash", None)
    msg = str(getattr(crash, "message", "") or "")
    if "not found" in msg and "fixture '" in msg:
        return "FixtureLookupError"
    if "not found" in raw_txt and "fixture '" in raw_txt:
        return "FixtureLookupError"
    if msg:
        head = msg.split(":", 1)[0].strip()
        if head and head.replace("_", "").replace(".", "").isalnum():
            return head.rsplit(".", 1)[-1]
    matches = _EXC_TYPE_LINE_RE.findall(raw_txt)
    if matches:
        return matches[-1].rsplit(".", 1)[-1]
    return "CollectError" if stage == "collect" else "Exception"


def _format_collection_failures(
    raw_failures: list[dict[str, Any]],
    collect_ms: float,
    root_real: str,
    llm: bool,
    llm_full_tb: bool,
) -> list[dict[str, Any]]:
    if not raw_failures:
        return [{
            "node_id": "<collection>",
            "duration_ms": collect_ms,
            "stage": "collect",
            "exc_type": "CollectError",
            "hit_project_code": False,
            "longrepr": "Interrupted: errors during collection",
        }]
    out: list[dict[str, Any]] = []
    for rf in raw_failures:
        txt = str(rf.get("longrepr") or "Interrupted: errors during collection")
        msg = _format_llm_longrepr_text(txt, root_real) if (llm and not llm_full_tb) else txt
        exc_type_name = rf.get("exc_type") or "CollectError"
        item_out: dict[str, Any] = {
            "node_id": rf.get("node_id") or "<collection>",
            "duration_ms": rf.get("duration_ms", 0.0),
            "stage": "collect",
            "exc_type": exc_type_name,
            "hit_project_code": False,
            "longrepr": _scrub_secrets_in_text(msg),
            "locals": None,
        }
        if rf.get("first_party_missing_symbol") or _is_first_party_missing_symbol(
            exc_type_name, None, txt, root_real
        ):
            item_out["first_party_missing_symbol"] = True
        out.append(item_out)
    return out


_PEP734_CEXT_MARKERS = (
    "does not support loading in subinterpreters",
    "single-phase initialization",
    "subinterpreters are not supported",
    "cannot be loaded in multiple interpreters",
)
_PEP734_PRIORITY_CEXTS = (
    "pydantic_core._pydantic_core",
    "yaml._yaml",
    "_yaml",
    "orjson",
    "msgspec._core",
    "ujson",
    "lxml.etree",
    "numpy._core._multiarray_umath",
    "pandas._libs.tslibs",
    "_cffi_backend",
    "cryptography.hazmat.bindings._rust",
    "greenlet._greenlet",
    "sqlalchemy.cyextension.collections",
    "markupsafe._speedups",
)


def _is_pep734_cext_error(txt: str) -> bool:
    low = txt.lower()
    return any(m in low for m in _PEP734_CEXT_MARKERS)


def _collect_preloaded_cext_modules() -> tuple[str, ...]:
    """Return up to 32 already-loaded non-stdlib C-extension module names for early sub-interpreter probing."""
    paths = sysconfig.get_paths()
    stdlib_prefixes: list[str] = []
    for key in ("stdlib", "platstdlib"):
        raw = paths.get(key) or ""
        if raw:
            sk = _canonical_fs_key(raw)
            stdlib_prefixes.append(sk if sk.endswith(os.sep) else sk + os.sep)

    eligible: list[str] = []
    eligible_set: set[str] = set()
    for name, mod in list(sys.modules.items()):
        if not name or mod is None:
            continue
        mfile = getattr(mod, "__file__", None)
        if not isinstance(mfile, str) or not mfile:
            continue
        low_f = mfile.lower()
        if not (low_f.endswith(".so") or low_f.endswith(".pyd")):
            continue
        norm_f = mfile.replace("\\", "/")
        # Virtualenv `site-packages` sits under `lib/pythonX.Y/`, so only skip stdlib paths outside site-packages.
        in_site = ("site-packages" in norm_f) or ("dist-packages" in norm_f)
        if not in_site:
            if "lib/python" in norm_f or "/DLLs/" in norm_f or "DLLs/" in norm_f:
                continue
            real_k = _canonical_fs_key(mfile)
            if any(real_k.startswith(sp) for sp in stdlib_prefixes):
                continue
        if name in ("time_machine", "_time_machine") or name.startswith("time_machine."):
            continue
        if name not in eligible_set:
            eligible_set.add(name)
            eligible.append(name)

    ordered: list[str] = []
    seen: set[str] = set()
    for pri in _PEP734_PRIORITY_CEXTS:
        if pri in eligible_set and pri not in seen:
            ordered.append(pri)
            seen.add(pri)
            if len(ordered) >= 32:
                return tuple(ordered)
    for name in eligible:
        if name not in seen:
            ordered.append(name)
            seen.add(name)
            if len(ordered) >= 32:
                break
    return tuple(ordered)


def _strip_to_after_site_packages(norm: str) -> str:
    best = norm
    for marker in ("/site-packages/", "/dist-packages/"):
        pos = best.rfind(marker)
        if pos >= 0:
            best = best[pos + len(marker) :]
    for prefix in ("site-packages/", "dist-packages/"):
        if best.startswith(prefix):
            best = best[len(prefix) :]
    return best


def _is_explicit_test_cov_source(norm: str) -> bool:
    if norm in _COLLECTED_TEST_RELS:
        return True
    scoped = _strip_to_after_site_packages(norm)
    parts = [p for p in scoped.split("/") if p]
    if any(p in ("tests", "testing") for p in parts):
        return True
    last = parts[-1] if parts else ""
    if (
        last in ("conftest", "conftest.py")
        or last.startswith("test_")
        or last.endswith(("_test", "_test.py"))
    ):
        return True
    if not scoped.endswith(".py") and "." in scoped:
        mod_parts = [p for p in scoped.split(".") if p]
        if any(
            p in ("tests", "testing", "conftest") or p.startswith("test_") or p.endswith("_test")
            for p in mod_parts
        ):
            return True
    return False


def _resolve_cov_package_fs_paths(norm: str) -> list[str]:
    """Resolve a bare package or module specifier via `importlib.util.find_spec`
    without importing the target package before coverage instrumentation starts."""
    pkg = norm.replace("/", ".").strip(".")
    if not pkg:
        return []
    parts = [p for p in pkg.split(".") if p]
    if not parts:
        return []
    top = parts[0]
    try:
        spec = importlib.util.find_spec(top)
    except Exception:
        spec = None
    found: list[str] = []
    if spec is not None:
        if len(parts) == 1:
            locs = getattr(spec, "submodule_search_locations", None) or ()
            for loc in locs:
                if loc and os.path.exists(loc):
                    found.append(os.path.abspath(loc))
            if not found:
                origin = getattr(spec, "origin", None)
                if origin and origin not in ("built-in", "frozen") and os.path.exists(origin):
                    found.append(os.path.abspath(origin))
        else:
            locs = getattr(spec, "submodule_search_locations", None) or ()
            for loc in locs:
                if not loc:
                    continue
                sub_base = os.path.join(loc, *parts[1:])
                if os.path.exists(sub_base):
                    found.append(os.path.abspath(sub_base))
                if os.path.isfile(sub_base + ".py"):
                    found.append(os.path.abspath(sub_base + ".py"))
            if not found and top in sys.modules:
                try:
                    sub_spec = importlib.util.find_spec(pkg)
                except Exception:
                    sub_spec = None
                if sub_spec is not None:
                    sub_locs = getattr(sub_spec, "submodule_search_locations", None) or ()
                    for loc in sub_locs:
                        if loc and os.path.exists(loc):
                            found.append(os.path.abspath(loc))
                    if not found:
                        origin = getattr(sub_spec, "origin", None)
                        if origin and origin not in ("built-in", "frozen") and os.path.exists(origin):
                            found.append(os.path.abspath(origin))
    deduped: list[str] = []
    for p in found:
        if p not in deduped:
            deduped.append(p)
    return deduped


def _cov_target_rel_key(
    cpath: str,
    canon: str,
    root_clean: str,
    root_pre: str,
    compiled_cov_paths: list[tuple[str, list[re.Pattern[str]]]] | None = None,
) -> str:
    if canon.startswith(root_pre):
        rel = canon[len(root_pre) :].replace("\\", "/").rstrip("/")
        if not _is_excluded_rel_parts(rel):
            return rel
    if compiled_cov_paths:
        # Check the un-dereferenced path before `canon` so symlinked `.tox` virtualenvs still match `[tool.coverage.paths]`.
        remapped = _remap_cov_path_to_rel(
            cpath, root_clean, compiled_cov_paths, allow_dir=True
        ) or _remap_cov_path_to_rel(
            canon, root_clean, compiled_cov_paths, allow_dir=True
        )
        if remapped:
            return remapped.replace("\\", "/").rstrip("/")
    if canon.startswith(root_pre):
        return canon[len(root_pre) :].replace("\\", "/").rstrip("/")
    return canon.replace("\\", "/").rstrip("/")


def _compile_explicit_cov_fs_targets(
    root_real: str,
    cov_sources: list[str] | tuple[str, ...] | None,
    compiled_cov_paths: list[tuple[str, list[re.Pattern[str]]]] | None = None,
) -> tuple[tuple[str, str, bool], ...]:
    if not cov_sources:
        return ()
    root_clean = _strip_win_verbatim_path(root_real)
    root_key = _canonical_fs_key(root_clean)
    root_pre = root_key if root_key.endswith(os.sep) else root_key + os.sep
    out: list[tuple[str, str, bool]] = []
    seen: set[tuple[str, str]] = set()
    for cs in cov_sources:
        raw = str(cs).strip()
        if not raw:
            continue
        norm = raw.replace("\\", "/").rstrip("/")
        while norm.startswith("./"):
            norm = norm[2:]
        if norm in ("", "."):
            continue
        cand = (
            _strip_win_verbatim_path(raw)
            if os.path.isabs(raw)
            else os.path.normpath(os.path.join(root_clean, *norm.split("/")))
        )
        from_pkg_spec = False
        if os.path.exists(cand):
            cand_paths = [cand]
        elif not os.path.isabs(raw):
            cand_paths = _resolve_cov_package_fs_paths(norm)
            from_pkg_spec = True
        else:
            cand_paths = []
        is_test_src = _is_explicit_test_cov_source(norm)
        for cpath in cand_paths:
            canon = _canonical_fs_key(cpath).rstrip(os.sep)
            if not canon or canon == root_key.rstrip(os.sep):
                continue
            if from_pkg_spec and canon.startswith(root_pre):
                in_root_rel = canon[len(root_pre) :].replace("\\", "/").rstrip("/")
                if not _is_excluded_rel_parts(in_root_rel):
                    continue
            rel_key = _cov_target_rel_key(
                cpath, canon, root_clean, root_pre, compiled_cov_paths
            )
            if not rel_key or rel_key == ".":
                continue
            key = (canon, rel_key)
            if key in seen:
                continue
            seen.add(key)
            out.append((canon, rel_key, is_test_src))
    return tuple(out)


def _collect_cov_resolved_sources(
    root_real: str,
    cov_sources: list[str] | tuple[str, ...] | None,
    cov_paths: list[list[str]] | tuple[tuple[str, ...], ...] | None = None,
) -> dict[str, list[str]]:
    if not cov_sources:
        return {}
    root_clean = _strip_win_verbatim_path(root_real)
    root_key = _canonical_fs_key(root_clean)
    root_pre = root_key if root_key.endswith(os.sep) else root_key + os.sep
    compiled = _compile_cov_path_aliases(root_clean, cov_paths)
    resolved: dict[str, list[str]] = {}
    for cs in cov_sources:
        raw = str(cs).strip()
        if not raw:
            continue
        norm = raw.replace("\\", "/").rstrip("/")
        while norm.startswith("./"):
            norm = norm[2:]
        if norm in ("", "."):
            continue
        cand = (
            _strip_win_verbatim_path(raw)
            if os.path.isabs(raw)
            else os.path.normpath(os.path.join(root_clean, *norm.split("/")))
        )
        from_pkg_spec = False
        if os.path.exists(cand):
            cand_paths = [cand]
        elif not os.path.isabs(raw):
            cand_paths = _resolve_cov_package_fs_paths(norm)
            from_pkg_spec = True
        else:
            cand_paths = []
        if not cand_paths:
            continue
        rel_keys: list[str] = []
        for cpath in cand_paths:
            canon = _canonical_fs_key(cpath).rstrip(os.sep)
            if not canon or canon == root_key.rstrip(os.sep):
                continue
            if from_pkg_spec and canon.startswith(root_pre):
                in_root_rel = canon[len(root_pre) :].replace("\\", "/").rstrip("/")
                if not _is_excluded_rel_parts(in_root_rel):
                    continue
            rk = _cov_target_rel_key(cpath, canon, root_clean, root_pre, compiled)
            if not from_pkg_spec and rk == norm:
                continue
            if rk and rk != "." and rk not in rel_keys:
                rel_keys.append(rk)
        if rel_keys:
            resolved[cs] = rel_keys
    return resolved


def _match_explicit_cov_target(
    real_key: str,
    explicit_targets: tuple[tuple[str, str, bool], ...],
) -> tuple[str, bool] | None:
    if not explicit_targets:
        return None
    for canon, rel_key, is_test_target in explicit_targets:
        if real_key == canon:
            return (rel_key, True)
        c_pre = canon if canon.endswith(os.sep) else canon + os.sep
        if real_key.startswith(c_pre):
            sub = real_key[len(c_pre) :].replace("\\", "/")
            in_cov = is_test_target or not _is_test_rel_path(sub)
            return (f"{rel_key}/{sub}", in_cov)
    return None


def _is_rel_in_explicit_cov_targets(
    rel: str,
    explicit_targets: tuple[tuple[str, str, bool], ...],
) -> bool:
    if not rel or not explicit_targets:
        return False
    norm_cmp = os.path.normcase(rel) if os.name == "nt" else rel
    for _canon, rel_key, _is_test in explicit_targets:
        rk_cmp = os.path.normcase(rel_key) if os.name == "nt" else rel_key
        if norm_cmp == rk_cmp or norm_cmp.startswith(rk_cmp + "/"):
            return True
    return False


def _expand_cov_path_alias_dirs(
    root_real: str,
    raw_cov_paths: list[list[str]] | tuple[tuple[str, ...], ...] | None,
) -> tuple[list[str], bool]:
    """Expand anchored `[tool.coverage.paths]` alias entries into existing directories
    so `coverage.py` keeps measuring external alias trees before path remapping."""
    alias_dirs: list[str] = []
    has_unanchored = False
    if not raw_cov_paths:
        return alias_dirs, has_unanchored
    import glob as _glob

    for grp in raw_cov_paths:
        if not isinstance(grp, (list, tuple)) or len(grp) < 2:
            continue
        for ra in grp[1:]:
            al = str(ra).strip().replace("\\", "/").rstrip("/")
            while al.startswith("./"):
                al = al[2:]
            if not al:
                continue
            if al[0] in ("*", "?", "["):
                has_unanchored = True
                continue
            cand = (
                al
                if os.path.isabs(al)
                else os.path.normpath(os.path.join(root_real, *al.split("/")))
            )
            matches = (
                sorted(_glob.glob(cand))
                if any(ch in cand for ch in ("*", "?", "["))
                else [cand]
            )
            for p in matches:
                if os.path.isdir(p):
                    d = p
                elif os.path.isfile(p):
                    d = os.path.dirname(p)
                else:
                    continue
                if d and d not in alias_dirs:
                    alias_dirs.append(d)
    return alias_dirs, has_unanchored


def _compile_cov_path_aliases(
    root_real: str, cov_paths: list[list[str]] | tuple[tuple[str, ...], ...] | None
) -> list[tuple[str, list[re.Pattern[str]]]]:
    if not cov_paths:
        return []
    root_posix = root_real.replace("\\", "/").rstrip("/")
    flags = re.IGNORECASE if os.name == "nt" else 0
    compiled: list[tuple[str, list[re.Pattern[str]]]] = []
    for group in cov_paths:
        if not group or len(group) < 2:
            continue
        canon_raw = str(group[0]).strip().replace("\\", "/").rstrip("/")
        while canon_raw.startswith("./"):
            canon_raw = canon_raw[2:]
        if os.path.isabs(canon_raw):
            canon_real = os.path.realpath(canon_raw).replace("\\", "/").rstrip("/")
            if canon_real == root_posix:
                canon_rel = ""
            elif canon_real.startswith(root_posix + "/"):
                canon_rel = canon_real[len(root_posix) + 1 :]
            else:
                continue
        else:
            canon_rel = "" if canon_raw in ("", ".") else canon_raw
        patterns: list[re.Pattern[str]] = []
        for raw_alias in group[1:]:
            alias = str(raw_alias).strip().replace("\\", "/").rstrip("/")
            while alias.startswith("./"):
                alias = alias[2:]
            if not alias:
                continue
            parts: list[str] = []
            for ch in alias:
                if ch == "*":
                    parts.append(".*")
                elif ch == "?":
                    parts.append(".")
                else:
                    parts.append(re.escape(ch))
            body = "".join(parts)
            prefix_re = "^" if (alias.startswith("/") or alias.startswith("*")) else "(?:^|/)"
            try:
                patterns.append(re.compile(f"{prefix_re}{body}(?:/(?P<suffix>.+)|$)", flags))
            except re.error:
                continue
        if patterns:
            compiled.append((canon_rel, patterns))
    return compiled


def _remap_cov_path_to_rel(
    real_path: str,
    root_real: str,
    compiled_paths: list[tuple[str, list[re.Pattern[str]]]],
    allow_dir: bool = False,
) -> str | None:
    if not compiled_paths:
        return None
    norm_real = real_path.replace("\\", "/")
    for canon_rel, patterns in compiled_paths:
        for pat in patterns:
            m = pat.search(norm_real)
            if not m:
                continue
            suffix = (m.group("suffix") or "").lstrip("/")
            cand_rel = f"{canon_rel}/{suffix}" if (canon_rel and suffix) else (canon_rel or suffix)
            cand_rel = cand_rel.strip("/")
            if not cand_rel or _is_excluded_rel_parts(cand_rel):
                continue
            cand_abs = os.path.join(root_real, *cand_rel.split("/"))
            if os.path.exists(cand_abs) if allow_dir else os.path.isfile(cand_abs):
                return cand_rel
    return None


def _is_rel_in_cov_scope(rel: str, cov_sources: list[str] | None) -> bool:
    is_test = _is_test_rel_path(rel)
    if not cov_sources:
        return not is_test
    for src in cov_sources:
        norm = src.rstrip("/").replace("\\", "/")
        if norm in ("", "."):
            if not is_test:
                return True
            continue
        if is_test and not _is_explicit_test_cov_source(norm):
            continue
        mod_path = norm.replace(".", "/")
        if (
            rel == norm
            or rel.startswith(f"{norm}/")
            or rel == f"src/{mod_path}.py"
            or rel.startswith(f"src/{mod_path}/")
            or rel == f"{mod_path}.py"
            or rel.startswith(f"{mod_path}/")
        ):
            return True
    return False


def _frame_matches_pkg_sources(
    filename: str,
    f_globals: Any,
    pkg_sources: tuple[str, ...],
) -> bool:
    if not pkg_sources:
        return False
    dunder_name = f_globals.get("__name__") if isinstance(f_globals, dict) else None
    if isinstance(dunder_name, str) and dunder_name and dunder_name != "__main__":
        mod_name = dunder_name
    else:
        spec = f_globals.get("__spec__") if isinstance(f_globals, dict) else None
        spec_name = getattr(spec, "name", None)
        if isinstance(spec_name, str) and spec_name and spec_name != "__main__":
            mod_name = spec_name
        else:
            base = os.path.basename(filename)
            mod_name = base[:-3] if base.endswith(".py") else (dunder_name if isinstance(dunder_name, str) else "")
    return any(mod_name == p or mod_name.startswith(p + ".") for p in pkg_sources)


class _SettraceHub:
    """Composes multiple `sys.settrace` subscribers (coverage + probes) safely across any uninstall order."""

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._subscribers: list[Any] = []
        self._prev_trace: Any = None
        self._active_dispatcher: Any = None

    def register(self, fn: Any) -> None:
        with self._lock:
            if fn in self._subscribers:
                return
            if not self._subscribers:
                prev = sys.gettrace()
                self._prev_trace = prev if (prev is None or callable(prev)) else None
            self._subscribers.append(fn)
            self._install_locked()

    def unregister(self, fn: Any) -> None:
        with self._lock:
            if fn not in self._subscribers:
                return
            self._subscribers.remove(fn)
            if not self._subscribers:
                if sys.gettrace() is self._active_dispatcher:
                    sys.settrace(self._prev_trace)
                self._active_dispatcher = None
                self._prev_trace = None
            else:
                self._install_locked()

    def _install_locked(self) -> None:
        subs = tuple(self._subscribers)
        prev = self._prev_trace
        if len(subs) == 1 and prev is None:
            disp = subs[0]
        else:
            def _dispatch(frame: Any, event: str, arg: Any) -> Any:
                locals_fns: list[Any] = []
                for sub in subs:
                    ret = sub(frame, event, arg)
                    if ret is not None:
                        locals_fns.append(ret)
                if prev is not None:
                    pret = prev(frame, event, arg)
                    if pret is not None:
                        locals_fns.append(pret)
                if not locals_fns:
                    return None
                if len(locals_fns) == 1:
                    return locals_fns[0]
                active_locals = list(locals_fns)

                def _local_mux(fr: Any, ev: str, a: Any) -> Any:
                    nxt_fns: list[Any] = []
                    for lf in active_locals:
                        r = lf(fr, ev, a)
                        if r is not None:
                            nxt_fns.append(r)
                    if not nxt_fns:
                        return None
                    active_locals[:] = nxt_fns
                    return _local_mux

                return _local_mux

            disp = _dispatch
        self._active_dispatcher = disp
        sys.settrace(disp)


_SETTRACE_HUB = _SettraceHub()


def _code_offset_to_line_map(code: types.CodeType, cache: dict[int, dict[int, int]]) -> dict[int, int]:
    cid = id(code)
    m = cache.get(cid)
    if m is not None:
        return m
    m = {}
    for start, end, line in code.co_lines():
        if line is not None:
            for off in range(start, end, 2):
                m[off] = line
    cache[cid] = m
    return m


_BRANCH_ALWAYS_JUMP_OPCODES = frozenset(
    dis.opmap[n]
    for n in ("JUMP_FORWARD", "JUMP_BACKWARD", "JUMP_BACKWARD_NO_INTERRUPT")
    if n in dis.opmap
)
_BRANCH_RETURN_OPCODES = frozenset(
    dis.opmap[n]
    for n in ("RETURN_VALUE", "RETURN_CONST", "RETURN_GENERATOR")
    if n in dis.opmap
)
_BRANCH_RAISE_OPCODES = frozenset(
    dis.opmap[n]
    for n in ("RAISE_VARARGS", "RERAISE")
    if n in dis.opmap
)
_BRANCH_JUMP_OPCODES = frozenset(dis.hasjrel) | frozenset(dis.hasjabs)


def _code_inst_map(
    code: types.CodeType,
    trail_cache: dict[int, dict[int, tuple[int, int | None, int | None]]],
) -> dict[int, tuple[int, int | None, int | None]]:
    cid = id(code)
    im = trail_cache.get(cid)
    if im is not None:
        return im
    raw_insts = list(dis.get_instructions(code))
    im = {}
    for idx_i, inst in enumerate(raw_insts):
        nxt = raw_insts[idx_i + 1].offset if idx_i + 1 < len(raw_insts) else None
        jt_raw = getattr(inst, "jump_target", None)
        jt = (
            jt_raw
            if isinstance(jt_raw, int)
            else (inst.argval if (inst.opcode in _BRANCH_JUMP_OPCODES and isinstance(inst.argval, int)) else None)
        )
        im[inst.offset] = (inst.opcode, jt, nxt)
    trail_cache[cid] = im
    return im


def _build_multiline_map(filename: str) -> dict[int, int]:
    if not filename or filename.startswith("<"):
        return {}
    try:
        with open(filename, "rb") as fh:
            raw = fh.read()
        tree = ast.parse(raw, filename=filename)
    except Exception:
        return {}
    lines_raw = raw.splitlines()
    n_lines = len(lines_raw)
    ml: dict[int, int] = {}

    def _map_range(start: int, end: int) -> None:
        if end > start:
            for ln in range(start, end + 1):
                ml[ln] = start

    def _first_stmt_line(st: ast.stmt) -> int:
        decs = getattr(st, "decorator_list", None)
        return min(st.lineno, decs[0].lineno) if decs else st.lineno

    def _header_end(start: int, expr_end: int, body: list[ast.stmt], limit_line: int | None = None) -> int:
        limit = (_first_stmt_line(body[0]) - 1) if body else (limit_line if limit_line is not None else expr_end)
        he = expr_end
        for ln in range(expr_end + 1, min(limit, n_lines) + 1):
            txt = lines_raw[ln - 1].strip()
            if txt and not txt.startswith(b"#"):
                he = ln
        return max(start, he)

    def _find_kw_back(lineno: int, kw: bytes, min_line: int) -> int:
        ln = lineno
        while ln > min_line:
            txt = lines_raw[ln - 1].lstrip()
            if txt.startswith(kw) and (len(txt) == len(kw) or txt[len(kw) : len(kw) + 1] in (b" ", b"\t", b"(", b":")):
                return ln
            ln -= 1
        return lineno

    def _visit(stmts: list[ast.stmt]) -> None:
        for st in stmts:
            s = getattr(st, "lineno", None)
            e = getattr(st, "end_lineno", None)
            if s is None or e is None:
                continue
            if isinstance(st, ast.If):
                _map_range(s, _header_end(s, st.test.end_lineno or s, st.body))
                _visit(st.body)
                _visit(st.orelse)
            elif isinstance(st, (ast.For, ast.AsyncFor)):
                expr_end = max(st.target.end_lineno or s, st.iter.end_lineno or s)
                _map_range(s, _header_end(s, expr_end, st.body))
                _visit(st.body)
                _visit(st.orelse)
            elif isinstance(st, ast.While):
                _map_range(s, _header_end(s, st.test.end_lineno or s, st.body))
                _visit(st.body)
                _visit(st.orelse)
            elif isinstance(st, (ast.With, ast.AsyncWith)):
                last_end = s
                for item in st.items:
                    last_end = max(
                        last_end,
                        item.context_expr.end_lineno or s,
                        (item.optional_vars.end_lineno or s) if item.optional_vars else s,
                    )
                _map_range(s, _header_end(s, last_end, st.body))
                _visit(st.body)
            elif isinstance(st, ast.Match):
                subj_end = st.subject.end_lineno or s
                first_case_limit = (
                    _find_kw_back(st.cases[0].pattern.lineno, b"case", subj_end) - 1
                    if st.cases
                    else subj_end
                )
                _map_range(s, _header_end(s, subj_end, [], first_case_limit))
                prev_end = subj_end
                for case in st.cases:
                    pat = case.pattern
                    cs = _find_kw_back(pat.lineno, b"case", prev_end)
                    ce = max(pat.end_lineno or cs, (case.guard.end_lineno or cs) if case.guard else cs)
                    _map_range(cs, _header_end(cs, ce, case.body))
                    _visit(case.body)
                    if case.body:
                        prev_end = case.body[-1].end_lineno or ce
            elif isinstance(st, (ast.Try, ast.TryStar)):
                _visit(st.body)
                for h in st.handlers:
                    hs = h.lineno
                    _map_range(hs, _header_end(hs, (h.type.end_lineno or hs) if h.type else hs, h.body))
                    _visit(h.body)
                _visit(st.orelse)
                _visit(st.finalbody)
            elif isinstance(st, (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef)):
                for dec in st.decorator_list:
                    _map_range(dec.lineno, dec.end_lineno or dec.lineno)
                if st.body:
                    _map_range(s, _header_end(s, s, st.body))
                _visit(st.body)
            else:
                _map_range(s, e)

    _visit(tree.body)
    return ml


def _file_multiline_map(filename: str, cache: dict[str, dict[int, int]]) -> dict[int, int]:
    ml = cache.get(filename)
    if ml is None:
        ml = _build_multiline_map(filename)
        cache[filename] = ml
    return ml


def _offset_to_line_fast(
    code: types.CodeType,
    off: int,
    off_cache: dict[int, dict[int, int]],
) -> int | None:
    omap = off_cache.get(id(code))
    if omap is not None:
        return omap.get(off)
    for start, end, line in code.co_lines():
        if start <= off < end:
            return line
    return None


def _resolve_branch_arc(
    code: types.CodeType,
    src_off: int,
    dst_off: int,
    off_cache: dict[int, dict[int, int]],
    trail_cache: dict[int, dict[int, tuple[int, int | None, int | None]]],
    ml_cache: dict[str, dict[int, int]] | None = None,
) -> tuple[int, int] | None:
    omap = _code_offset_to_line_map(code, off_cache)
    raw_fl = omap.get(src_off)
    if raw_fl is None:
        return None
    ml = _file_multiline_map(code.co_filename, ml_cache) if ml_cache is not None else {}
    fl = ml.get(raw_fl, raw_fl)
    raw_tl = omap.get(dst_off)
    tl = ml.get(raw_tl, raw_tl) if raw_tl is not None else None
    if tl is not None and tl != fl:
        return (fl, tl)
    im = _code_inst_map(code, trail_cache)
    dst_info = im.get(dst_off)
    if dst_info is None:
        return None
    tl = None
    cur: int | None = dst_off
    seen: set[int] = set()
    while cur is not None and cur not in seen:
        seen.add(cur)
        info = im.get(cur)
        if info is None:
            break
        raw_l2 = omap.get(cur)
        if raw_l2 is not None:
            l2 = ml.get(raw_l2, raw_l2)
            if l2 != fl:
                tl = l2
                break
        op, jt, nxt = info
        if op in _BRANCH_ALWAYS_JUMP_OPCODES and jt is not None:
            cur = jt
            continue
        if op in _BRANCH_RETURN_OPCODES:
            tl = -(code.co_firstlineno or 1)
            break
        if op in _BRANCH_RAISE_OPCODES or jt is not None:
            break
        cur = nxt
    if tl is None or tl == fl:
        return None
    return (fl, tl)


_ACTIVE_SLOT_HIT_CV: contextvars.ContextVar[list[bool] | None] = contextvars.ContextVar(
    "_ryjin_slot_hit",
    default=None,
)


class _ScopedCoverageController:
    """Target-scoped local `LINE`/branch coverage, dynamic reachability, and project-hit tracker on `COVERAGE_TOOL_ID = 1`, with Python 3.11 `sys.settrace` fallback."""

    def __init__(
        self,
        root_real: str,
        cov_sources: list[str] | None,
        enable_cov: bool,
        track_dyn_reach: bool,
        active_test_rel: list[str],
        cov_hits: dict[str, set[int]],
        dyn_reach: dict[str, set[str]],
        track_project_hit: bool = False,
        item_hit_project: list[bool] | None = None,
        cov_branch: bool = False,
        branch_arcs: dict[str, set[tuple[int, int]]] | None = None,
        cov_paths: list[list[str]] | tuple[tuple[str, ...], ...] | None = None,
        replay_record: bool = False,
        basetemp: str | None = None,
    ) -> None:
        self.root_real = _strip_win_verbatim_path(root_real)
        self.root_key = _canonical_fs_key(self.root_real)
        self.prefix = self.root_key if self.root_key.endswith(os.sep) else self.root_key + os.sep
        self.cov_sources = list(cov_sources or ())
        self._raw_cov_paths = list(cov_paths or ())
        self._compiled_cov_paths = _compile_cov_path_aliases(self.root_real, cov_paths)
        self._explicit_cov_targets = _compile_explicit_cov_fs_targets(
            self.root_real, self.cov_sources, self._compiled_cov_paths
        )
        self.enable_cov = bool(enable_cov)
        self.cov_branch = bool(enable_cov and cov_branch)
        self.track_dyn_reach = bool(track_dyn_reach)
        self.track_project_hit = bool(track_project_hit)
        self.replay_record = bool(replay_record)
        self._replay_observer: Any = None
        self.py_start_calls = 0
        self.branch_cb_calls: int = 0
        self.item_hit_project = item_hit_project
        self.active_test_rel = active_test_rel
        self.cov_hits = cov_hits
        self.branch_arcs: dict[str, set[tuple[int, int]]] = branch_arcs if branch_arcs is not None else {}
        self.dyn_reach = dyn_reach
        self._mon: Any = None
        self._active = False
        self._prev_profile: Any = None
        self._profile_active = False
        self._settrace_cb: Any = None
        self._py_cov: Any = None
        # Key CodeType maps by id(code) with pinned refs because CPython's CodeType.__eq__/__hash__ ignores co_filename.
        self._bound_code_ids: set[int] = set()
        self._bound_code_refs: list[types.CodeType] = []
        self._code_hit_sets: dict[int, set[int]] = {}
        self._code_arc_sets: dict[int, set[tuple[int, int]]] = {}
        self._legacy_first_dst: dict[tuple[int, int], int] = {}
        self._off_to_line_cache: dict[int, dict[int, int]] = {}
        self._branch_trail_cache: dict[int, dict[int, tuple[int, int | None, int | None]]] = {}
        self._ml_cache: dict[str, dict[int, int]] = {}
        self._cls_cache_full: dict[str, tuple[bool, bool, bool, str]] = {}
        # Cache positive `--cov=<pkg>` file matches per canonical rel path so aliased reloads stay traced.
        self._traced_pkg_files: set[str] = set()
        cov_all_first_party = not self.cov_sources
        cov_dir_sources: list[str] = []
        cov_pkg_sources: list[str] = []
        for cs in self.cov_sources:
            norm = cs.replace("\\", "/").rstrip("/")
            while norm.startswith("./"):
                norm = norm[2:]
            if norm in ("", "."):
                cov_all_first_party = True
                continue
            cand_abs = (
                _strip_win_verbatim_path(cs)
                if os.path.isabs(cs)
                else os.path.normpath(os.path.join(self.root_real, *norm.split("/")))
            )
            if os.path.exists(cand_abs):
                cand_rel = _normalize_rel_posix(cand_abs, self.root_real).rstrip("/")
                if cand_rel in ("", "."):
                    cov_all_first_party = True
                elif cand_rel not in cov_dir_sources:
                    cov_dir_sources.append(cand_rel)
            else:
                pkg = norm.replace("/", ".")
                if pkg and pkg not in cov_pkg_sources:
                    cov_pkg_sources.append(pkg)
        self._cov_all_first_party = cov_all_first_party
        self._cov_dir_sources = tuple(cov_dir_sources)
        self._cov_pkg_sources = tuple(cov_pkg_sources)
        explicit_pkg_names: set[str] = set()
        if self._explicit_cov_targets and self._cov_pkg_sources:
            exp_canons = {cp for cp, _rk, _it in self._explicit_cov_targets}
            for pkg in self._cov_pkg_sources:
                for p_fs in _resolve_cov_package_fs_paths(pkg):
                    if _canonical_fs_key(p_fs).rstrip(os.sep) in exp_canons:
                        explicit_pkg_names.add(pkg)
                        break
        self._explicit_pkg_names = frozenset(explicit_pkg_names)
        self._used_branch_split = False
        cov_source_keys: list[str] = []
        for canon_p, _rel_k, _is_t in self._explicit_cov_targets:
            cov_source_keys.append(canon_p if canon_p.endswith(os.sep) else canon_p + os.sep)
        for cs in self.cov_sources:
            if not cs:
                continue
            cs_abs = (
                _strip_win_verbatim_path(cs)
                if os.path.isabs(cs)
                else os.path.normpath(os.path.join(self.root_real, *cs.replace("\\", "/").split("/")))
            )
            if os.path.exists(cs_abs):
                try:
                    csk = _canonical_fs_key(cs_abs)
                    sk = csk if csk.endswith(os.sep) else csk + os.sep
                    if sk not in cov_source_keys:
                        cov_source_keys.append(sk)
                except Exception:
                    pass

        def _overlaps(a_dir: str, b_dir: str) -> bool:
            return a_dir == b_dir or a_dir.startswith(b_dir) or b_dir.startswith(a_dir)

        rej: list[str] = []
        raw_to_real: list[tuple[str, str]] = []
        root_venv_cands = {
            _canonical_fs_key(os.path.join(self.root_key, ".venv")),
            _canonical_fs_key(os.path.join(self.root_key, "venv")),
        }
        for raw_cand in (
            sys.prefix,
            sys.base_prefix,
            tempfile.gettempdir(),
            basetemp,
            os.path.join(self.root_key, ".venv"),
            os.path.join(self.root_key, "venv"),
        ):
            if not raw_cand:
                continue
            try:
                rk = _canonical_fs_key(raw_cand)
            except Exception:
                continue
            rp = rk if rk.endswith(os.sep) else rk + os.sep
            is_root_venv = rk in root_venv_cands
            if not is_root_venv and _overlaps(rp, self.prefix):
                continue
            if any(_overlaps(rp, csk) for csk in cov_source_keys):
                continue
            if rp not in rej:
                rej.append(rp)
            raw_norm = (
                os.path.normcase(os.path.normpath(raw_cand))
                if os.name == "nt"
                else os.path.normpath(raw_cand)
            )
            raw_p = raw_norm if raw_norm.endswith(os.sep) else raw_norm + os.sep
            if raw_p != rp and not (not is_root_venv and _overlaps(raw_p, self.prefix)):
                if not any(_overlaps(raw_p, csk) for csk in cov_source_keys):
                    if raw_p not in rej:
                        rej.append(raw_p)
                    if not any(existing_raw == raw_p for existing_raw, _ in raw_to_real):
                        raw_to_real.append((raw_p, rp))
        self._fast_reject_prefixes: tuple[str, ...] = tuple(rej)
        self._fast_reject_raw_to_real: tuple[tuple[str, str], ...] = tuple(raw_to_real)

    def _classify_full(self, fn: str | None) -> tuple[bool, bool, bool, str]:
        if not fn or fn.startswith("<"):
            return (False, False, False, "")
        cached = self._cls_cache_full.get(fn)
        if cached is not None:
            return cached
        if self._fast_reject_prefixes and os.path.isabs(fn):
            fn_cmp = os.path.normcase(fn) if os.name == "nt" else fn
            if fn_cmp.startswith(self._fast_reject_prefixes):
                if not self._compiled_cov_paths:
                    res = (False, False, False, "")
                    self._cls_cache_full[fn] = res
                    return res
                alt_fast = _remap_cov_path_to_rel(fn, self.root_real, self._compiled_cov_paths)
                if alt_fast is None and self._fast_reject_raw_to_real:
                    for raw_p, real_p in self._fast_reject_raw_to_real:
                        if fn_cmp.startswith(raw_p):
                            alt_fast = _remap_cov_path_to_rel(
                                real_p + fn_cmp[len(raw_p) :],
                                self.root_real,
                                self._compiled_cov_paths,
                            )
                            if alt_fast is not None:
                                break
                if alt_fast is None:
                    res = (False, False, False, "")
                    self._cls_cache_full[fn] = res
                    return res
        real = _canonical_fs_key(fn)
        if real == _HOST_FILE_REAL:
            res = (False, False, False, "")
            self._cls_cache_full[fn] = res
            return res
        exp_match = _match_explicit_cov_target(real, self._explicit_cov_targets)
        if exp_match is not None:
            exp_rel, exp_in_cov = exp_match
            exp_is_test = not exp_in_cov
            in_proj_exp = (self.track_dyn_reach or self.track_project_hit) and not exp_is_test
            res = (self.enable_cov and exp_in_cov, False, in_proj_exp, exp_rel)
            self._cls_cache_full[fn] = res
            return res
        remapped = False
        if real.startswith(self.prefix):
            rel = real[len(self.prefix) :].replace("\\", "/")
            if (_is_excluded_rel_parts(rel) or not _is_rel_in_cov_scope(rel, self.cov_sources)) and self._compiled_cov_paths:
                alt = _remap_cov_path_to_rel(real, self.root_real, self._compiled_cov_paths)
                if alt:
                    rel = alt
                    remapped = True
        elif self._compiled_cov_paths:
            alt = _remap_cov_path_to_rel(real, self.root_real, self._compiled_cov_paths)
            if not alt:
                res = (False, False, False, "")
                self._cls_cache_full[fn] = res
                return res
            rel = alt
            remapped = True
        else:
            res = (False, False, False, "")
            self._cls_cache_full[fn] = res
            return res
        if not remapped and _is_excluded_rel_parts(rel):
            res = (False, False, False, "")
            self._cls_cache_full[fn] = res
            return res
        is_test = _is_test_rel_path(rel)
        in_dir_cov = False
        in_pkg_cov = False
        if self.enable_cov:
            if (self._cov_all_first_party and not is_test) or (
                remapped and _is_rel_in_cov_scope(rel, self.cov_sources)
            ):
                in_dir_cov = True
            elif self._cov_dir_sources:
                for d in self._cov_dir_sources:
                    if (not is_test or _is_explicit_test_cov_source(d)) and (
                        rel == d or rel.startswith(d + "/")
                    ):
                        in_dir_cov = True
                        break
            if not in_dir_cov and self._cov_pkg_sources:
                for p in self._cov_pkg_sources:
                    if is_test and not _is_explicit_test_cov_source(p):
                        continue
                    mp = p.replace(".", "/")
                    if (
                        rel == f"src/{mp}.py"
                        or rel.startswith(f"src/{mp}/")
                        or rel == f"{mp}.py"
                        or rel.startswith(f"{mp}/")
                    ):
                        in_pkg_cov = True
                        break
        in_proj = (self.track_dyn_reach or self.track_project_hit) and not is_test
        res = (in_dir_cov, in_pkg_cov, in_proj, rel)
        self._cls_cache_full[fn] = res
        return res

    def _classify(self, fn: str | None) -> tuple[bool, bool, str]:
        in_dir_cov, in_pkg_cov, in_proj, rel = self._classify_full(fn)
        return (in_dir_cov or in_pkg_cov, in_proj, rel)

    def reset_item_project_hit(self) -> None:
        if self.item_hit_project is not None:
            self.item_hit_project[0] = False
        if (
            self._active
            and self._mon is not None
            and self.track_project_hit
            and not self.enable_cov
            and not self.track_dyn_reach
            and not self.replay_record
        ):
            try:
                self._mon.set_events(COVERAGE_TOOL_ID, self._mon.events.PY_START)
            except Exception:
                pass

    def _install_settrace(self) -> bool:
        classify_full = self._classify_full
        pkg_sources = self._cov_pkg_sources
        traced_pkg_files = self._traced_pkg_files
        cov_branch = self.cov_branch
        dyn_reach = self.dyn_reach
        track_dyn_reach = self.track_dyn_reach
        item_hit_project = self.item_hit_project
        active_test_rel = self.active_test_rel
        if self.enable_cov and pkg_sources:
            for mod in list(sys.modules.values()):
                mfile = getattr(mod, "__file__", None)
                if not mfile:
                    continue
                in_dir_cov, in_pkg_cov, _, m_rel = classify_full(mfile)
                if (
                    not in_dir_cov
                    and in_pkg_cov
                    and m_rel
                    and _frame_matches_pkg_sources(mfile, getattr(mod, "__dict__", None), pkg_sources)
                ):
                    traced_pkg_files.add(m_rel)

        def _global_trace(frame: Any, event: str, _arg: Any) -> Any:
            if event != "call" or frame.f_code.co_name == "__annotate__":
                return None
            in_dir_cov, in_pkg_cov, in_proj, rel = classify_full(frame.f_code.co_filename)
            obs = self._replay_observer
            if obs is not None and rel:
                obs(frame.f_code, rel)
            if in_proj:
                slot_box = _ACTIVE_SLOT_HIT_CV.get()
                if slot_box is not None:
                    slot_box[0] = True
                elif item_hit_project is not None:
                    item_hit_project[0] = True
                if track_dyn_reach:
                    t = active_test_rel[0]
                    if t:
                        ds = dyn_reach.get(rel)
                        if ds is None:
                            ds = set()
                            dyn_reach[rel] = ds
                        ds.add(t)
            in_cov = in_dir_cov
            if not in_cov and in_pkg_cov:
                if rel in traced_pkg_files:
                    in_cov = True
                elif _frame_matches_pkg_sources(frame.f_code.co_filename, frame.f_globals, pkg_sources):
                    traced_pkg_files.add(rel)
                    in_cov = True
            if not in_cov:
                return None
            hit_set = self.cov_hits.get(rel)
            if hit_set is None:
                hit_set = set()
                self.cov_hits[rel] = hit_set
            if cov_branch:
                arc_set = self.branch_arcs.get(rel)
                if arc_set is None:
                    arc_set = set()
                    self.branch_arcs[rel] = arc_set
                prev_line = [None]

                def _trace_lines_and_arcs(fr: Any, ev: str, _a: Any) -> Any:
                    if ev == "line":
                        cur = fr.f_lineno
                        hit_set.add(cur)
                        pl = prev_line[0]
                        if pl is not None:
                            arc_set.add((pl, cur))
                        prev_line[0] = cur
                    elif ev == "return":
                        pl = prev_line[0]
                        if pl is not None:
                            arc_set.add((pl, -(fr.f_code.co_firstlineno or 1)))
                    return _trace_lines_and_arcs

                return _trace_lines_and_arcs

            def _trace_lines_only(fr: Any, ev: str, _a: Any) -> Any:
                if ev == "line":
                    hit_set.add(fr.f_lineno)
                return _trace_lines_only

            return _trace_lines_only

        self._settrace_cb = _global_trace
        _SETTRACE_HUB.register(_global_trace)
        return True

    def _install_py_cov_ctracer(self) -> bool:
        try:
            import coverage as _cov_mod

            c_sources: list[str] = []
            c_pkgs: list[str] = []
            for canon_p, _rel_k, _is_t in self._explicit_cov_targets:
                if canon_p and canon_p not in c_sources:
                    c_sources.append(canon_p)
            for d in self._cov_dir_sources:
                d_abs = os.path.join(self.root_real, *d.split("/"))
                if d_abs not in c_sources:
                    c_sources.append(d_abs)
            if self._cov_all_first_party and self.root_real not in c_sources:
                c_sources.append(self.root_real)
            for p in self._cov_pkg_sources:
                if p not in self._explicit_pkg_names and p not in c_pkgs:
                    c_pkgs.append(p)
            cov_kwargs: dict[str, Any] = {
                "data_file": None,
                "branch": self.cov_branch,
                "config_file": False,
                "auto_data": False,
            }
            if c_sources or self._raw_cov_paths:
                # `coverage.py`'s `source=` accepts directories or import names, not individual file paths.
                dir_sources: list[str] = []
                for cs in c_sources:
                    d_src = os.path.dirname(cs) if os.path.isfile(cs) else cs
                    if d_src and d_src not in dir_sources:
                        dir_sources.append(d_src)
                alias_dirs, has_unanchored_alias = _expand_cov_path_alias_dirs(
                    self.root_real, self._raw_cov_paths
                )
                for ad in alias_dirs:
                    if ad not in dir_sources:
                        dir_sources.append(ad)
                needs_site_packages = bool(c_pkgs) or any(
                    seg in ("site-packages", "dist-packages")
                    for d in dir_sources
                    for seg in d.replace("\\", "/").split("/")
                )
                if dir_sources and not (has_unanchored_alias and not needs_site_packages):
                    cov_kwargs["source"] = dir_sources
            if c_pkgs:
                cov_kwargs["source_pkgs"] = c_pkgs
            with warnings.catch_warnings():
                warnings.simplefilter("ignore")
                cov_obj = _cov_mod.Coverage(**cov_kwargs)
                cov_obj.start()
            self._py_cov = cov_obj
            return True
        except Exception:
            self._py_cov = None
            return False

    def _harvest_py_cov(self) -> None:
        cov_obj = self._py_cov
        if cov_obj is None:
            return
        self._py_cov = None
        try:
            with warnings.catch_warnings():
                warnings.simplefilter("ignore")
                cov_obj.stop()
                data = cov_obj.get_data()
            for mf in data.measured_files():
                in_dir_cov, in_pkg_cov, _, rel = self._classify_full(mf)
                if not (in_dir_cov or in_pkg_cov) or not rel:
                    continue
                if self.cov_branch:
                    raw_arcs = data.arcs(mf) or ()
                    if raw_arcs:
                        ls = self.cov_hits.setdefault(rel, set())
                        bs = self.branch_arcs.setdefault(rel, set())
                        for a, b in raw_arcs:
                            if a > 0:
                                ls.add(int(a))
                            if b > 0:
                                ls.add(int(b))
                            if a > 0 and a != b:
                                bs.add((int(a), int(b)))
                else:
                    raw_lns = data.lines(mf) or ()
                    if raw_lns:
                        self.cov_hits.setdefault(rel, set()).update(int(x) for x in raw_lns if x > 0)
        except Exception:
            pass

    def install(self) -> bool:
        if not self.enable_cov and not self.track_dyn_reach and not self.track_project_hit and not self.replay_record:
            return False
        force_settrace = os.environ.get("RYJIN_FORCE_SETTRACE") == "1"
        mon = None if force_settrace else getattr(sys, "monitoring", None)
        if mon is None:
            if self.enable_cov and not self.replay_record and not self.track_dyn_reach and not force_settrace:
                if self._install_py_cov_ctracer():
                    if self.track_project_hit and self.item_hit_project is not None:
                        item_hit_project = self.item_hit_project
                        classify = self._classify
                        prev_prof = sys.getprofile()

                        def _prof_cov(frame: Any, event: str, arg: Any) -> Any:
                            if event == "call":
                                slot_box = _ACTIVE_SLOT_HIT_CV.get()
                                if slot_box is not None:
                                    if not slot_box[0] and classify(frame.f_code.co_filename)[1]:
                                        slot_box[0] = True
                                elif not item_hit_project[0]:
                                    if classify(frame.f_code.co_filename)[1]:
                                        item_hit_project[0] = True
                            if prev_prof is not None:
                                return prev_prof(frame, event, arg)
                            return None

                        if prev_prof is None or callable(prev_prof):
                            self._prev_profile = prev_prof
                            self._profile_active = True
                            sys.setprofile(_prof_cov)
                    return True
            if self.enable_cov or self.track_dyn_reach or self.replay_record:
                return self._install_settrace()
            if self.track_project_hit and self.item_hit_project is not None:
                item_hit_project = self.item_hit_project
                classify = self._classify
                prev_prof = sys.getprofile()

                def _prof(frame: Any, event: str, arg: Any) -> Any:
                    if event == "call":
                        slot_box = _ACTIVE_SLOT_HIT_CV.get()
                        if slot_box is not None:
                            if not slot_box[0] and classify(frame.f_code.co_filename)[1]:
                                slot_box[0] = True
                        elif not item_hit_project[0]:
                            if classify(frame.f_code.co_filename)[1]:
                                item_hit_project[0] = True
                    if prev_prof is not None:
                        return prev_prof(frame, event, arg)
                    return None

                if prev_prof is None or callable(prev_prof):
                    self._prev_profile = prev_prof
                    self._profile_active = True
                    sys.setprofile(_prof)
                    return True
                return self._install_settrace()
            return False
        try:
            mon.restart_events()
            mon.use_tool_id(COVERAGE_TOOL_ID, "ryjin_scoped_cov")
        except Exception:
            return False

        self._mon = mon
        self._active = True
        disable = mon.DISABLE
        line_ev = mon.events.LINE
        cov_branch = self.cov_branch
        force_legacy_branch = os.environ.get("RYJIN_FORCE_LEGACY_BRANCH") == "1"
        has_split_branch = (
            cov_branch
            and (not force_legacy_branch)
            and hasattr(mon.events, "BRANCH_LEFT")
            and hasattr(mon.events, "BRANCH_RIGHT")
        )
        self._used_branch_split = has_split_branch
        local_mask = line_ev
        if cov_branch:
            local_mask |= mon.events.PY_RETURN
            if has_split_branch:
                local_mask |= mon.events.BRANCH_LEFT | mon.events.BRANCH_RIGHT
            elif hasattr(mon.events, "BRANCH"):
                local_mask |= mon.events.BRANCH
        off_cache = self._off_to_line_cache
        trail_cache = self._branch_trail_cache
        ml_cache = self._ml_cache
        dyn_reach = self.dyn_reach
        track_dyn_reach = self.track_dyn_reach
        item_hit_project = self.item_hit_project
        active_test_rel = self.active_test_rel
        classify_full = self._classify_full
        pkg_sources = self._cov_pkg_sources
        traced_pkg_files = self._traced_pkg_files
        enable_cov = self.enable_cov

        def _bind_code(code: types.CodeType, rel: str) -> None:
            cid = id(code)
            if cid in self._bound_code_ids:
                return
            try:
                mon.set_local_events(COVERAGE_TOOL_ID, code, local_mask)
            except Exception:
                return
            self._bound_code_ids.add(cid)
            self._bound_code_refs.append(code)
            s = self.cov_hits.get(rel)
            if s is None:
                s = set()
                self.cov_hits[rel] = s
            self._code_hit_sets[cid] = s
            if cov_branch:
                a = self.branch_arcs.get(rel)
                if a is None:
                    a = set()
                    self.branch_arcs[rel] = a
                self._code_arc_sets[cid] = a

        def _on_py_start(code: types.CodeType, _offset: int) -> Any:
            if code.co_name == "__annotate__":
                return disable
            self.py_start_calls += 1
            in_dir_cov, in_pkg_cov, in_proj, rel = classify_full(code.co_filename)
            obs = self._replay_observer
            if obs is not None and rel:
                obs(code, rel)
            in_cov = in_dir_cov
            cid = id(code)
            if not in_cov and in_pkg_cov and cid not in self._bound_code_ids:
                if rel in traced_pkg_files:
                    in_cov = True
                else:
                    try:
                        fr = sys._getframe(1)
                    except ValueError:
                        fr = None
                    if _frame_matches_pkg_sources(
                        code.co_filename,
                        fr.f_globals if fr is not None else None,
                        pkg_sources,
                    ):
                        traced_pkg_files.add(rel)
                        in_cov = True
            if not in_cov and not in_proj:
                return disable
            if in_cov and cid not in self._bound_code_ids:
                _bind_code(code, rel)
            if in_proj:
                slot_box = _ACTIVE_SLOT_HIT_CV.get()
                if slot_box is not None:
                    slot_box[0] = True
                elif item_hit_project is not None:
                    item_hit_project[0] = True
                if track_dyn_reach:
                    t = active_test_rel[0]
                    if t:
                        ds = dyn_reach.get(rel)
                        if ds is None:
                            ds = set()
                            dyn_reach[rel] = ds
                        ds.add(t)
                    return None
                if self.track_project_hit:
                    if not enable_cov and self._replay_observer is None and slot_box is None:
                        try:
                            mon.set_events(COVERAGE_TOOL_ID, 0)
                        except Exception:
                            pass
                    return None
                return disable
            return disable

        def _on_line(code: types.CodeType, line: int) -> Any:
            s = self._code_hit_sets.get(id(code))
            if s is not None:
                s.add(line)
            return disable

        def _on_py_return(code: types.CodeType, off: int, _retval: Any) -> Any:
            a = self._code_arc_sets.get(id(code))
            if a is not None:
                fl = _offset_to_line_fast(code, off, off_cache)
                if fl is not None:
                    a.add((fl, -(code.co_firstlineno or 1)))
            return disable

        def _on_branch_split(code: types.CodeType, src_off: int, dst_off: int) -> Any:
            a = self._code_arc_sets.get(id(code))
            if a is not None:
                arc = _resolve_branch_arc(code, src_off, dst_off, off_cache, trail_cache, ml_cache)
                if arc is not None:
                    a.add(arc)
            return disable

        def _on_branch_legacy(code: types.CodeType, src_off: int, dst_off: int) -> Any:
            self.branch_cb_calls += 1
            cid = id(code)
            a = self._code_arc_sets.get(cid)
            if a is None:
                return disable
            # Read via `self` so replay capsule boundaries can swap `_legacy_first_dst`.
            legacy_first = self._legacy_first_dst
            key = (cid, src_off)
            first = legacy_first.get(key)
            if first == dst_off:
                return None
            arc = _resolve_branch_arc(code, src_off, dst_off, off_cache, trail_cache, ml_cache)
            if arc is not None:
                a.add(arc)
            # On Python 3.12-3.13, `BRANCH` covers both directions, so only disable after two distinct destinations.
            if first is None:
                legacy_first[key] = dst_off
                return None
            return disable

        try:
            mon.register_callback(COVERAGE_TOOL_ID, mon.events.PY_START, _on_py_start)
            if enable_cov:
                mon.register_callback(COVERAGE_TOOL_ID, line_ev, _on_line)
                if cov_branch:
                    mon.register_callback(COVERAGE_TOOL_ID, mon.events.PY_RETURN, _on_py_return)
                    if has_split_branch:
                        mon.register_callback(COVERAGE_TOOL_ID, mon.events.BRANCH_LEFT, _on_branch_split)
                        mon.register_callback(COVERAGE_TOOL_ID, mon.events.BRANCH_RIGHT, _on_branch_split)
                    elif hasattr(mon.events, "BRANCH"):
                        mon.register_callback(COVERAGE_TOOL_ID, mon.events.BRANCH, _on_branch_legacy)
                for mod in list(sys.modules.values()):
                    mfile = getattr(mod, "__file__", None)
                    if not mfile:
                        continue
                    in_dir_cov, in_pkg_cov, _, m_rel = classify_full(mfile)
                    mod_dict = getattr(mod, "__dict__", None)
                    if not in_dir_cov:
                        if not in_pkg_cov or not (
                            m_rel in traced_pkg_files
                            or _frame_matches_pkg_sources(mfile, mod_dict, pkg_sources)
                        ):
                            continue
                        if m_rel:
                            traced_pkg_files.add(m_rel)
                    for co in _iter_module_codes(mod):
                        co_in_dir, co_in_pkg, _, co_rel = classify_full(co.co_filename)
                        if co_in_dir or (
                            co_in_pkg
                            and (
                                co_rel in traced_pkg_files
                                or _frame_matches_pkg_sources(co.co_filename, mod_dict, pkg_sources)
                            )
                        ):
                            if co_in_pkg and co_rel:
                                traced_pkg_files.add(co_rel)
                            _bind_code(co, co_rel)
            mon.set_events(COVERAGE_TOOL_ID, mon.events.PY_START)
        except Exception:
            self.uninstall()
            return False
        return True

    def uninstall(self) -> None:
        self._harvest_py_cov()
        if self._settrace_cb is not None:
            _SETTRACE_HUB.unregister(self._settrace_cb)
            self._settrace_cb = None
        if self._profile_active:
            sys.setprofile(self._prev_profile)
            self._prev_profile = None
            self._profile_active = False
        if not self._active or self._mon is None:
            return
        mon = self._mon
        for co in self._bound_code_refs:
            try:
                mon.set_local_events(COVERAGE_TOOL_ID, co, 0)
            except Exception:
                pass
        self._bound_code_ids.clear()
        self._bound_code_refs.clear()
        self._code_hit_sets.clear()
        self._code_arc_sets.clear()
        self._legacy_first_dst.clear()
        self._off_to_line_cache.clear()
        self._branch_trail_cache.clear()
        self._ml_cache.clear()
        self._traced_pkg_files.clear()
        try:
            mon.set_events(COVERAGE_TOOL_ID, 0)
            mon.register_callback(COVERAGE_TOOL_ID, mon.events.PY_START, None)
            if self.enable_cov:
                mon.register_callback(COVERAGE_TOOL_ID, mon.events.LINE, None)
                if self.cov_branch:
                    mon.register_callback(COVERAGE_TOOL_ID, mon.events.PY_RETURN, None)
                    if self._used_branch_split:
                        mon.register_callback(COVERAGE_TOOL_ID, mon.events.BRANCH_LEFT, None)
                        mon.register_callback(COVERAGE_TOOL_ID, mon.events.BRANCH_RIGHT, None)
                    elif hasattr(mon.events, "BRANCH"):
                        mon.register_callback(COVERAGE_TOOL_ID, mon.events.BRANCH, None)
            mon.free_tool_id(COVERAGE_TOOL_ID)
        except Exception:
            pass
        self._active = False
        self._mon = None


def _safe_emit(emit_progress: Any, ev: dict[str, Any]) -> None:
    if emit_progress is None:
        return
    try:
        emit_progress(ev)
    except OSError:
        pass
    except Exception:
        pass


class _ProgressBatcher:
    """Coalesces test outcome deltas into compact streaming progress events."""

    def __init__(self, emit_fn: Any, flush_interval_s: float = 0.04) -> None:
        self._emit_fn = emit_fn
        self._flush_interval_s = flush_interval_s
        self._passed = 0
        self._failed = 0
        self._skipped = 0
        self._reruns = 0
        self._last_file = ""
        self._last_flush = time.monotonic()

    def record(
        self,
        passed: int = 0,
        failed: int = 0,
        skipped: int = 0,
        reruns: int = 0,
        file: str = "",
    ) -> None:
        if self._emit_fn is None:
            return
        if passed or failed or skipped or reruns:
            self._passed += passed
            self._failed += failed
            self._skipped += skipped
            self._reruns += reruns
            if file:
                self._last_file = file
        if failed > 0 or (
            (self._passed or self._failed or self._skipped or self._reruns)
            and (time.monotonic() - self._last_flush) >= self._flush_interval_s
        ):
            self.flush(force=True)

    def flush(self, force: bool = False) -> None:
        if self._emit_fn is None:
            return
        if not (self._passed or self._failed or self._skipped or self._reruns):
            return
        now = time.monotonic()
        if not force and (now - self._last_flush) < self._flush_interval_s:
            return
        ev = {
            "phase": "step",
            "passed": self._passed,
            "failed": self._failed,
            "skipped": self._skipped,
            "reruns": self._reruns,
            "file": self._last_file,
        }
        self._passed = 0
        self._failed = 0
        self._skipped = 0
        self._reruns = 0
        self._last_flush = now
        try:
            self._emit_fn(ev)
        except OSError:
            pass
        except Exception:
            pass


def _safe_llm_repr(
    val: Any,
    max_chars: int = 240,
    max_depth: int = 2,
    _depth: int = 0,
    secret_sink: set[str] | None = None,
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
            if _is_secret_name(ks):
                if secret_sink is not None:
                    _record_secret_val(v, secret_sink)
                vs = "'[REDACTED]'"
            else:
                vs = _safe_llm_repr(
                    v,
                    max_chars=max_chars,
                    max_depth=max_depth,
                    _depth=_depth + 1,
                    secret_sink=secret_sink,
                )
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
            parts.append(
                _safe_llm_repr(
                    item,
                    max_chars=max_chars,
                    max_depth=max_depth,
                    _depth=_depth + 1,
                    secret_sink=secret_sink,
                )
            )
        out = "[" + ", ".join(parts) + "]"
    elif isinstance(val, tuple):
        if _depth >= max_depth:
            return f"(...({len(val)} items))"
        parts = []
        for idx, item in enumerate(val):
            if idx >= 12:
                parts.append(f"...(+{len(val) - idx})")
                break
            parts.append(
                _safe_llm_repr(
                    item,
                    max_chars=max_chars,
                    max_depth=max_depth,
                    _depth=_depth + 1,
                    secret_sink=secret_sink,
                )
            )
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
            parts.append(
                _safe_llm_repr(
                    item,
                    max_chars=max_chars,
                    max_depth=max_depth,
                    _depth=_depth + 1,
                    secret_sink=secret_sink,
                )
            )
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
    secret_sink: set[str] | None = None,
) -> str:
    if _is_secret_name(name):
        if secret_sink is not None:
            _record_secret_val(val, secret_sink)
        return "[REDACTED]"
    return _safe_llm_repr(val, max_chars=max_chars, max_depth=max_depth, secret_sink=secret_sink)


def _snapshot_frame_locals(
    frame: Any,
    filter_vars: set[str] | None = None,
    max_chars: int = 240,
    max_depth: int = 2,
    secret_sink: set[str] | None = None,
) -> dict[str, dict[str, str]]:
    out: dict[str, dict[str, str]] = {}
    if frame is None:
        return out
    try:
        items = list(frame.f_locals.items())
    except Exception:
        return out
    local_secrets: set[str] = set()
    for k, v in items:
        if k.startswith("__") or k.startswith("@py_") or isinstance(v, types.ModuleType):
            continue
        if _is_secret_name(k):
            _record_secret_val(v, local_secrets)
        if filter_vars and k not in filter_vars:
            continue
        out[k] = {
            "type": type(v).__name__,
            "value": _redact_var_value(
                k,
                v,
                max_chars=max_chars,
                max_depth=max_depth,
                secret_sink=local_secrets,
            ),
        }
    if secret_sink is not None:
        secret_sink.update(local_secrets)
    _scrub_locals_dict(out, local_secrets)
    return out


def _extract_tb_locals(
    tb: Any,
    root_real: str,
    max_chars: int = 240,
    max_depth: int = 2,
    secret_sink: set[str] | None = None,
) -> dict[str, dict[str, str]] | None:
    deepest_fp = None
    test_frame = None
    cur = tb
    collected_secrets: set[str] = set()
    try:
        while cur is not None:
            fr = cur.tb_frame
            fn = fr.f_code.co_filename
            if _is_first_party_file(fn, root_real):
                _collect_frame_secret_values(fr, collected_secrets)
                deepest_fp = fr
                if fr.f_code.co_name.startswith("test_"):
                    test_frame = fr
            cur = cur.tb_next
        merged: dict[str, dict[str, str]] = {}
        if test_frame is not None:
            merged.update(
                _snapshot_frame_locals(
                    test_frame,
                    max_chars=max_chars,
                    max_depth=max_depth,
                    secret_sink=collected_secrets,
                )
            )
        if deepest_fp is not None and deepest_fp is not test_frame:
            merged.update(
                _snapshot_frame_locals(
                    deepest_fp,
                    max_chars=max_chars,
                    max_depth=max_depth,
                    secret_sink=collected_secrets,
                )
            )
        if secret_sink is not None:
            secret_sink.update(collected_secrets)
        if merged:
            _scrub_locals_dict(merged, collected_secrets)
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
        self._settrace_cb: Any = None
        self._fn_cache: dict[str, str] = {}
        self._line_by_file: dict[str, list[dict[str, Any]]] = {}
        self._func_by_mod: dict[str, list[dict[str, Any]]] = {}
        for sp in specs:
            if sp["mode"] == "line":
                self._line_by_file.setdefault(sp["file"], []).append(sp)
            else:
                self._func_by_mod.setdefault(sp["module"], []).append(sp)

    def _capture_probe_event(self, code: types.CodeType, lineno: int, frame: Any) -> dict[str, Any]:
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

    def _install_settrace(self) -> None:
        line_by_file = self._line_by_file
        func_by_mod = self._func_by_mod
        fn_cache = self._fn_cache
        pending_probe: dict[int, list[tuple[int, str]]] = {}

        def _real_fn(raw_fn: str) -> str:
            cached = fn_cache.get(raw_fn)
            if cached is not None:
                return cached
            real = "" if (not raw_fn or raw_fn.startswith("<")) else _canonical_fs_key(raw_fn)
            fn_cache[raw_fn] = real
            return real

        def _global_trace(frame: Any, event: str, _arg: Any) -> Any:
            if event != "call":
                return None
            code = frame.f_code
            if func_by_mod:
                mod_name = frame.f_globals.get("__name__", "")
                fspecs = func_by_mod.get(mod_name)
                if fspecs:
                    qname = getattr(code, "co_qualname", code.co_name)
                    cname = code.co_name
                    with self.lock:
                        for sp in fspecs:
                            key = sp["key"]
                            if self.hits[key] >= self.max_hits:
                                continue
                            if qname == sp["qualname"] or cname == sp["qualname"]:
                                self.hits[key] += 1
                                ev_dict = self._capture_probe_event(code, frame.f_lineno, frame)
                                ev_dict["_probe_key"] = key
                                self.collected.append(ev_dict)
            if not line_by_file:
                return None
            real = _real_fn(code.co_filename)
            lspecs = line_by_file.get(real)
            if not lspecs:
                return None
            with self.lock:
                active_targets = [
                    (sp["line"], sp["key"])
                    for sp in lspecs
                    if self.hits[sp["key"]] < self.max_hits
                ]
            if not active_targets:
                return None

            def _local_trace(fr: Any, ev: str, _a: Any) -> Any:
                fid = id(fr)
                if ev in ("line", "return", "exception"):
                    pend = pending_probe.pop(fid, None)
                    if pend:
                        with self.lock:
                            for tline, key in pend:
                                if self.hits[key] < self.max_hits:
                                    self.hits[key] += 1
                                    ev_dict = self._capture_probe_event(fr.f_code, tline, fr)
                                    ev_dict["_probe_key"] = key
                                    self.collected.append(ev_dict)
                if ev == "line":
                    cur_ln = fr.f_lineno
                    matching = [
                        (tline, key)
                        for tline, key in active_targets
                        if tline == cur_ln and self.hits[key] < self.max_hits
                    ]
                    if matching:
                        pending_probe[fid] = matching
                if ev == "return":
                    pending_probe.pop(fid, None)
                    return None
                if fid in pending_probe or any(self.hits[k] < self.max_hits for _, k in active_targets):
                    return _local_trace
                return None

            return _local_trace

        self._settrace_cb = _global_trace
        self._installed = True
        _SETTRACE_HUB.register(_global_trace)

    def install(self) -> None:
        if not self.specs:
            return
        force_settrace = os.environ.get("RYJIN_FORCE_SETTRACE") == "1"
        mon = None if force_settrace else getattr(sys, "monitoring", None)
        if mon is None:
            self._install_settrace()
            return
        try:
            mon.use_tool_id(PROBE_TOOL_ID, "ryjin_probe")
        except Exception:
            return
        self._mon = mon
        self._installed = True
        disable = mon.DISABLE
        _capture = self._capture_probe_event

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
        if self._settrace_cb is not None:
            _SETTRACE_HUB.unregister(self._settrace_cb)
            self._settrace_cb = None
            self._installed = False
            return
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
import atexit, importlib, json as _json_boot, marshal, os, signal as _sig_boot, sys, time, zlib

_EMBEDDED_CFG = __RYJIN_EMBEDDED_CFG__
_boot_dir = os.environ.get("RYJIN_COV_BOOT_DIR", "") or _EMBEDDED_CFG.get("boot_dir", "")
if _boot_dir and _boot_dir in sys.path:
    sys.path.remove(_boot_dir)

_spool_dir = os.environ.get("RYJIN_COV_SPOOL_DIR", "") or _EMBEDDED_CFG.get("spool_dir", "")
_src_root = os.environ.get("RYJIN_COV_SRC_ROOT", "") or _EMBEDDED_CFG.get("src_root", "")
_subproc_cov = (
    os.environ.get("RYJIN_SUBPROC_COV", "") == "1"
    if "RYJIN_SUBPROC_COV" in os.environ
    else bool(_EMBEDDED_CFG.get("subproc_cov", False))
)
_subproc_branch = (
    os.environ.get("RYJIN_SUBPROC_COV_BRANCH", "") == "1"
    if "RYJIN_SUBPROC_COV_BRANCH" in os.environ
    else bool(_EMBEDDED_CFG.get("subproc_branch", False))
)
_cov_paths_raw = os.environ.get("RYJIN_COV_PATHS_JSON", "") or _EMBEDDED_CFG.get("cov_paths_json", "")
_ml_cache_dir = os.environ.get("RYJIN_COV_ML_CACHE_DIR", "") or _EMBEDDED_CFG.get("ml_cache_dir", "")
_cov_rel_prefixes_raw = (
    os.environ.get("RYJIN_COV_REL_PREFIXES_JSON", "") or _EMBEDDED_CFG.get("cov_rel_prefixes_json", "")
)
_cov_explicit_raw = (
    os.environ.get("RYJIN_COV_EXPLICIT_TARGETS_JSON", "") or _EMBEDDED_CFG.get("cov_explicit_targets_json", "")
)
_force_settrace = os.environ.get("RYJIN_FORCE_SETTRACE", "0") == "1"
_active_test = os.environ.get("RYJIN_ACTIVE_TEST_FILE", "")
_excl_parts = {".venv", "venv", "site-packages", "dist-packages", "_pytest", "pluggy"}
_argv0_base = os.path.basename(sys.argv[0]) if sys.argv else ""
_is_ryjin_internal = (
    (len(sys.argv) >= 2 and sys.argv[1] in ("--spawn-worker", "--cold", "--tcp", "--dap"))
    or (_argv0_base == "_subproc_zygote.py" and "--server" in sys.argv[1:3])
)
_env_spool_check = os.environ.get("RYJIN_COV_SPOOL_DIR", "")
_emb_spool_check = str(_EMBEDDED_CFG.get("spool_dir", "") or "")
_already_installed = (
    getattr(sys, "_ryjin_subproc_cov_pid", None) == os.getpid()
    or (bool(_env_spool_check) and bool(_emb_spool_check) and _env_spool_check != _emb_spool_check)
)

if (
    _spool_dir
    and os.path.isdir(_spool_dir)
    and _src_root
    and not _is_ryjin_internal
    and not _already_installed
):
    sys._ryjin_subproc_cov_pid = os.getpid()
    _self_file = os.path.realpath(__file__)
    import json as _json
    import re as _re
    _root_real = os.path.realpath(_src_root)
    _root_posix = _root_real.replace("\\", "/").rstrip("/")
    _prefix = _root_real if _root_real.endswith(os.sep) else _root_real + os.sep
    _explicit_targets = []
    if _cov_explicit_raw:
        try:
            _parsed_exp = _json.loads(_cov_explicit_raw)
            if isinstance(_parsed_exp, list):
                for _item in _parsed_exp:
                    if isinstance(_item, list) and len(_item) >= 3:
                        _cp = os.path.realpath(str(_item[0])).rstrip(os.sep)
                        _rk = str(_item[1]).replace("\\", "/").rstrip("/")
                        if _cp and _rk:
                            _explicit_targets.append((_cp, _rk, bool(_item[2])))
        except Exception:
            _explicit_targets = []
    _cov_rel_prefixes = ()
    if _cov_rel_prefixes_raw:
        try:
            _parsed_pre = _json.loads(_cov_rel_prefixes_raw)
            if isinstance(_parsed_pre, list):
                _cov_rel_prefixes = tuple(
                    str(_p).replace("\\", "/").rstrip("/")
                    for _p in _parsed_pre
                    if isinstance(_p, str) and _p.replace("\\", "/").rstrip("/")
                )
        except Exception:
            _cov_rel_prefixes = ()
    _use_ml_disk = bool(_ml_cache_dir and os.path.isdir(_ml_cache_dir))
    _cov_path_rules = []
    _raw_cov_paths = []
    if _cov_paths_raw:
        try:
            _re_flags = _re.IGNORECASE if os.name == "nt" else 0
            _parsed_cov_paths = _json.loads(_cov_paths_raw)
            if isinstance(_parsed_cov_paths, list):
                _raw_cov_paths = _parsed_cov_paths
            for _grp in _raw_cov_paths:
                if not isinstance(_grp, list) or len(_grp) < 2:
                    continue
                _cr = str(_grp[0]).strip().replace("\\", "/").rstrip("/")
                while _cr.startswith("./"):
                    _cr = _cr[2:]
                if os.path.isabs(_cr):
                    _creal = os.path.realpath(_cr).replace("\\", "/").rstrip("/")
                    if _creal == _root_posix:
                        _crel = ""
                    elif _creal.startswith(_root_posix + "/"):
                        _crel = _creal[len(_root_posix) + 1:]
                    else:
                        continue
                else:
                    _crel = "" if _cr in ("", ".") else _cr
                _pats = []
                for _ra in _grp[1:]:
                    _al = str(_ra).strip().replace("\\", "/").rstrip("/")
                    while _al.startswith("./"):
                        _al = _al[2:]
                    if not _al:
                        continue
                    _body = "".join(".*" if _c == "*" else ("." if _c == "?" else _re.escape(_c)) for _c in _al)
                    _pre = "^" if (_al.startswith("/") or _al.startswith("*")) else "(?:^|/)"
                    try:
                        _pats.append(_re.compile(f"{_pre}{_body}(?:/(?P<suffix>.+)|$)", _re_flags))
                    except _re.error:
                        pass
                if _pats:
                    _cov_path_rules.append((_crel, _pats))
        except Exception:
            _cov_path_rules = []
    _fast_reject_prefixes = ()
    if not _cov_path_rules and not _explicit_targets:
        _rej = []
        for _p_raw in (sys.base_prefix, sys.exec_prefix):
            if not _p_raw:
                continue
            _pr = os.path.realpath(_p_raw)
            _pr_sep = _pr if _pr.endswith(os.sep) else _pr + os.sep
            if not _root_real.startswith(_pr_sep) and _root_real != _pr:
                _rej.append(_pr_sep)
                if _p_raw != _pr:
                    _rej.append(_p_raw if _p_raw.endswith(os.sep) else _p_raw + os.sep)
        for _vname in (".venv", "venv"):
            _rej.append(os.path.join(_root_real, _vname) + os.sep)
        _fast_reject_prefixes = tuple(dict.fromkeys(_rej))
    _lines = {}
    _branches = {}
    _reached = set()
    _rel_cache = {}
    _off_cache = {}
    _trail_cache = {}
    _bound_ids = set()
    _code_rel = {}
    _code_refs = []
    import dis as _dis
    _jmp_ops = frozenset(
        _dis.opmap[n]
        for n in ("JUMP_FORWARD", "JUMP_BACKWARD", "JUMP_BACKWARD_NO_INTERRUPT")
        if n in _dis.opmap
    )
    _ret_ops = frozenset(
        _dis.opmap[n]
        for n in ("RETURN_VALUE", "RETURN_CONST", "RETURN_GENERATOR")
        if n in _dis.opmap
    )
    _raise_ops = frozenset(
        _dis.opmap[n]
        for n in ("RAISE_VARARGS", "RERAISE")
        if n in _dis.opmap
    )
    _jump_ops = frozenset(_dis.hasjrel) | frozenset(_dis.hasjabs)
    _mon = None if _force_settrace else getattr(sys, "monitoring", None)
    _tool_id = getattr(_mon, "COVERAGE_ID", 1) if _mon is not None else 1
    _mon_ok = False
    _used_settrace = False
    _cov_obj = None

    def _remap_path(real):
        if not _cov_path_rules:
            return ""
        _np = real.replace("\\", "/")
        for _crel, _pats in _cov_path_rules:
            for _pat in _pats:
                _m = _pat.search(_np)
                if not _m:
                    continue
                _suf = (_m.group("suffix") or "").lstrip("/")
                _cand = f"{_crel}/{_suf}" if (_crel and _suf) else (_crel or _suf)
                _cand = _cand.strip("/")
                if not _cand or any(_seg in _excl_parts for _seg in _cand.split("/")):
                    continue
                if os.path.isfile(os.path.join(_root_real, *_cand.split("/"))):
                    return _cand
        return ""

    def _match_explicit(real):
        if not _explicit_targets:
            return None
        for _cp, _rk, _is_t in _explicit_targets:
            if real == _cp:
                return _rk
            _cpre = _cp if _cp.endswith(os.sep) else _cp + os.sep
            if real.startswith(_cpre):
                _sub = real[len(_cpre):].replace("\\", "/")
                if not _is_t:
                    _sp = _sub.split("/")
                    _sf = _sp[-1]
                    if (
                        _sf == "conftest.py"
                        or (_sf.startswith("test_") and _sf.endswith(".py"))
                        or _sf.endswith("_test.py")
                        or any(_sg in ("tests", "testing") for _sg in _sp[:-1])
                    ):
                        return ""
                return f"{_rk}/{_sub}"
        return None

    def _to_rel(fn):
        cached = _rel_cache.get(fn)
        if cached is not None:
            return cached
        if not fn or fn.startswith("<"):
            _rel_cache[fn] = ""
            return ""
        if _fast_reject_prefixes and fn.startswith(_fast_reject_prefixes):
            _rel_cache[fn] = ""
            return ""
        real = os.path.realpath(fn)
        if real == _self_file:
            _rel_cache[fn] = ""
            return ""
        _exp = _match_explicit(real)
        if _exp is not None:
            _rel_cache[fn] = _exp
            return _exp
        if real.startswith(_prefix):
            rel = real[len(_prefix):].replace("\\", "/")
            parts = rel.split("/")
            if parts[-1] == "zygote_host.py" or any(p in _excl_parts for p in parts):
                rel = _remap_path(real)
        else:
            rel = _remap_path(real)
        _rel_cache[fn] = rel
        return rel

    from bisect import bisect_right as _bisect_right

    def _lookup_line(tbl, off):
        starts, ends, lns = tbl
        idx = _bisect_right(starts, off) - 1
        if idx >= 0 and off < ends[idx]:
            return lns[idx]
        return None

    def _o2l(co):
        cid = id(co)
        tbl = _off_cache.get(cid)
        if tbl is not None:
            return tbl
        starts = []
        ends = []
        lns = []
        for s, e, l in co.co_lines():
            if l is not None:
                starts.append(s)
                ends.append(e)
                lns.append(l)
        tbl = (tuple(starts), tuple(ends), tuple(lns))
        _off_cache[cid] = tbl
        _code_refs.append(co)
        return tbl

    if _mon is not None:
        try:
            _disable = _mon.DISABLE
            _mon.use_tool_id(_tool_id, "ryjin_subproc_cov")
            if _subproc_cov:
                _local_mask = _mon.events.LINE
                _has_split = False
                if _subproc_branch:
                    _has_split = (
                        os.environ.get("RYJIN_FORCE_LEGACY_BRANCH") != "1"
                        and hasattr(_mon.events, "BRANCH_LEFT")
                        and hasattr(_mon.events, "BRANCH_RIGHT")
                    )
                    _local_mask |= _mon.events.PY_RETURN
                    if _has_split:
                        _local_mask |= _mon.events.BRANCH_LEFT | _mon.events.BRANCH_RIGHT
                    elif hasattr(_mon.events, "BRANCH"):
                        _local_mask |= _mon.events.BRANCH

                def _on_start_cov(code, _offset):
                    if code.co_name == "__annotate__":
                        return _disable
                    rel = _to_rel(code.co_filename)
                    if not rel:
                        return _disable
                    _reached.add(rel)
                    if _cov_rel_prefixes and not any(
                        rel == _p or rel.startswith(_p + "/") for _p in _cov_rel_prefixes
                    ):
                        return _disable
                    cid = id(code)
                    if cid not in _bound_ids:
                        _bound_ids.add(cid)
                        _code_rel[cid] = rel
                        _code_refs.append(code)
                        try:
                            _mon.set_local_events(_tool_id, code, _local_mask)
                        except Exception:
                            pass
                    return _disable

                def _on_line(code, lineno):
                    rel = _code_rel.get(id(code))
                    if rel is not None:
                        s = _lines.get(rel)
                        if s is None:
                            s = set()
                            _lines[rel] = s
                        s.add(lineno)
                    return _disable

                _mon.register_callback(_tool_id, _mon.events.PY_START, _on_start_cov)
                _mon.register_callback(_tool_id, _mon.events.LINE, _on_line)
                if _subproc_branch:
                    _first_br = {}
                    _ml_cache = {}
                    def _get_ml(fn):
                        ml = _ml_cache.get(fn)
                        if ml is not None:
                            return ml
                        ml = {}
                        _cache_fp = ""
                        if fn and not fn.startswith("<"):
                            if _use_ml_disk:
                                try:
                                    _st = os.stat(fn)
                                    _h = zlib.crc32(os.fsencode(fn)) & 0xFFFFFFFF
                                    _cache_fp = os.path.join(
                                        _ml_cache_dir, f"ml_{_h:08x}_{_st.st_mtime_ns}_{_st.st_size}.marshal"
                                    )
                                    if os.path.isfile(_cache_fp):
                                        with open(_cache_fp, "rb") as _cfh:
                                            _loaded = marshal.loads(_cfh.read())
                                        if isinstance(_loaded, dict):
                                            _ml_cache[fn] = _loaded
                                            return _loaded
                                except Exception:
                                    _cache_fp = ""
                            try:
                                import ast as _ast
                                with open(fn, "rb") as _fh:
                                    _raw = _fh.read()
                                _tree = _ast.parse(_raw, filename=fn)
                                _lraw = _raw.splitlines()
                                _nl = len(_lraw)
                                def _mr(s, e):
                                    if e > s:
                                        for _ln in range(s, e + 1):
                                            ml[_ln] = s
                                def _fsl(st):
                                    _ds = getattr(st, "decorator_list", None)
                                    return min(st.lineno, _ds[0].lineno) if _ds else st.lineno
                                def _he(s, ee, body, lim=None):
                                    _lm = (_fsl(body[0]) - 1) if body else (lim if lim is not None else ee)
                                    _h = ee
                                    for _ln in range(ee + 1, min(_lm, _nl) + 1):
                                        _t = _lraw[_ln - 1].strip()
                                        if _t and not _t.startswith(b"#"):
                                            _h = _ln
                                    return max(s, _h)
                                def _fkb(lno, kw, mlno):
                                    _ln = lno
                                    while _ln > mlno:
                                        _t = _lraw[_ln - 1].lstrip()
                                        if _t.startswith(kw) and (len(_t) == len(kw) or _t[len(kw):len(kw)+1] in (b" ", b"\t", b"(", b":")):
                                            return _ln
                                        _ln -= 1
                                    return lno
                                def _vis(stmts):
                                    for _st in stmts:
                                        _s = getattr(_st, "lineno", None)
                                        _e = getattr(_st, "end_lineno", None)
                                        if _s is None or _e is None:
                                            continue
                                        if isinstance(_st, _ast.If):
                                            _mr(_s, _he(_s, _st.test.end_lineno or _s, _st.body))
                                            _vis(_st.body); _vis(_st.orelse)
                                        elif isinstance(_st, (_ast.For, _ast.AsyncFor)):
                                            _mr(_s, _he(_s, max(_st.target.end_lineno or _s, _st.iter.end_lineno or _s), _st.body))
                                            _vis(_st.body); _vis(_st.orelse)
                                        elif isinstance(_st, _ast.While):
                                            _mr(_s, _he(_s, _st.test.end_lineno or _s, _st.body))
                                            _vis(_st.body); _vis(_st.orelse)
                                        elif isinstance(_st, (_ast.With, _ast.AsyncWith)):
                                            _le = _s
                                            for _it in _st.items:
                                                _le = max(_le, _it.context_expr.end_lineno or _s, (_it.optional_vars.end_lineno or _s) if _it.optional_vars else _s)
                                            _mr(_s, _he(_s, _le, _st.body))
                                            _vis(_st.body)
                                        elif isinstance(_st, _ast.Match):
                                            _se = _st.subject.end_lineno or _s
                                            _fc = (_fkb(_st.cases[0].pattern.lineno, b"case", _se) - 1) if _st.cases else _se
                                            _mr(_s, _he(_s, _se, [], _fc))
                                            _pe = _se
                                            for _cs in _st.cases:
                                                _cl = _fkb(_cs.pattern.lineno, b"case", _pe)
                                                _ce = max(_cs.pattern.end_lineno or _cl, (_cs.guard.end_lineno or _cl) if _cs.guard else _cl)
                                                _mr(_cl, _he(_cl, _ce, _cs.body))
                                                _vis(_cs.body)
                                                if _cs.body:
                                                    _pe = _cs.body[-1].end_lineno or _ce
                                        elif isinstance(_st, (_ast.Try, _ast.TryStar)):
                                            _vis(_st.body)
                                            for _h in _st.handlers:
                                                _mr(_h.lineno, _he(_h.lineno, (_h.type.end_lineno or _h.lineno) if _h.type else _h.lineno, _h.body))
                                                _vis(_h.body)
                                            _vis(_st.orelse); _vis(_st.finalbody)
                                        elif isinstance(_st, (_ast.FunctionDef, _ast.AsyncFunctionDef, _ast.ClassDef)):
                                            for _dc in _st.decorator_list:
                                                _mr(_dc.lineno, _dc.end_lineno or _dc.lineno)
                                            if _st.body:
                                                _mr(_s, _he(_s, _s, _st.body))
                                            _vis(_st.body)
                                        else:
                                            _mr(_s, _e)
                                _vis(_tree.body)
                                if _cache_fp:
                                    _tmp_fp = f"{_cache_fp}.{os.getpid()}.tmp"
                                    try:
                                        with open(_tmp_fp, "wb") as _cfh:
                                            _cfh.write(marshal.dumps(ml))
                                        os.replace(_tmp_fp, _cache_fp)
                                    except Exception:
                                        try:
                                            os.unlink(_tmp_fp)
                                        except OSError:
                                            pass
                            except Exception:
                                ml = {}
                        _ml_cache[fn] = ml
                        return ml

                    def _inst_map(co):
                        cid = id(co)
                        im = _trail_cache.get(cid)
                        if im is not None:
                            return im
                        raw_i = list(_dis.get_instructions(co))
                        im = {}
                        for idx_i, inst in enumerate(raw_i):
                            jt_raw = getattr(inst, "jump_target", None)
                            jt = (
                                jt_raw
                                if isinstance(jt_raw, int)
                                else (inst.argval if (inst.opcode in _jump_ops and isinstance(inst.argval, int)) else None)
                            )
                            im[inst.offset] = (
                                inst.opcode,
                                jt,
                                raw_i[idx_i + 1].offset if idx_i + 1 < len(raw_i) else None,
                            )
                        _trail_cache[cid] = im
                        _code_refs.append(co)
                        return im

                    def _on_ret(code, off, _retval):
                        cid = id(code)
                        rel = _code_rel.get(cid)
                        if rel is None:
                            return _disable
                        om = _off_cache.get(cid)
                        if om is not None:
                            fl = _lookup_line(om, off)
                        else:
                            fl = None
                            for _s, _e, _l in code.co_lines():
                                if _s <= off < _e:
                                    fl = _l
                                    break
                        if fl is not None:
                            _branches.setdefault(rel, set()).add((fl, -(code.co_firstlineno or 1)))
                        return _disable

                    def _on_br(code, src_off, dst_off):
                        cid = id(code)
                        rel = _code_rel.get(cid)
                        if rel is None:
                            return _disable
                        if not _has_split:
                            key = (cid, src_off)
                            first = _first_br.get(key)
                            if first == dst_off:
                                return None
                        m = _o2l(code)
                        raw_fl = _lookup_line(m, src_off)
                        if raw_fl is not None:
                            ml = _get_ml(code.co_filename)
                            fl = ml.get(raw_fl, raw_fl)
                            raw_tl = _lookup_line(m, dst_off)
                            tl = ml.get(raw_tl, raw_tl) if raw_tl is not None else None
                            if tl is None or tl == fl:
                                im = _inst_map(code)
                                if dst_off in im:
                                    tl = None
                                    cur = dst_off
                                    seen = set()
                                    while cur is not None and cur not in seen:
                                        seen.add(cur)
                                        info = im.get(cur)
                                        if info is None:
                                            break
                                        raw_l2 = _lookup_line(m, cur)
                                        if raw_l2 is not None:
                                            l2 = ml.get(raw_l2, raw_l2)
                                            if l2 != fl:
                                                tl = l2
                                                break
                                        op, jt, nxt = info
                                        if op in _jmp_ops and jt is not None:
                                            cur = jt
                                            continue
                                        if op in _ret_ops:
                                            tl = -(code.co_firstlineno or 1)
                                            break
                                        if op in _raise_ops or jt is not None:
                                            break
                                        cur = nxt
                            if tl is not None and tl != fl:
                                _branches.setdefault(rel, set()).add((fl, tl))
                        if _has_split:
                            return _disable
                        if first is None:
                            _first_br[key] = dst_off
                            return None
                        return _disable

                    _mon.register_callback(_tool_id, _mon.events.PY_RETURN, _on_ret)
                    if _has_split:
                        _mon.register_callback(_tool_id, _mon.events.BRANCH_LEFT, _on_br)
                        _mon.register_callback(_tool_id, _mon.events.BRANCH_RIGHT, _on_br)
                    elif hasattr(_mon.events, "BRANCH"):
                        _mon.register_callback(_tool_id, _mon.events.BRANCH, _on_br)
                _mon.set_events(_tool_id, _mon.events.PY_START)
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
    if not _mon_ok and _subproc_cov and not _force_settrace:
        try:
            import coverage as _cov_mod
            _cov_kwargs = {
                "data_file": None,
                "branch": _subproc_branch,
                "config_file": False,
                "auto_data": False,
            }
            _alias_dirs = []
            _has_unanchored_alias = False
            if _raw_cov_paths:
                import glob as _glob
                for _grp in _raw_cov_paths:
                    if not isinstance(_grp, list) or len(_grp) < 2:
                        continue
                    for _ra in _grp[1:]:
                        _al = str(_ra).strip().replace("\\", "/").rstrip("/")
                        while _al.startswith("./"):
                            _al = _al[2:]
                        if not _al:
                            continue
                        if _al[0] in ("*", "?", "["):
                            _has_unanchored_alias = True
                            continue
                        _cand = (
                            _al
                            if os.path.isabs(_al)
                            else os.path.normpath(os.path.join(_root_real, *_al.split("/")))
                        )
                        _matches = (
                            sorted(_glob.glob(_cand))
                            if any(_ch in _cand for _ch in ("*", "?", "["))
                            else [_cand]
                        )
                        for _p in _matches:
                            if os.path.isdir(_p):
                                _d = _p
                            elif os.path.isfile(_p):
                                _d = os.path.dirname(_p)
                            else:
                                continue
                            if _d and _d not in _alias_dirs:
                                _alias_dirs.append(_d)
            _alias_needs_sp = any(
                _seg in ("site-packages", "dist-packages")
                for _d in _alias_dirs
                for _seg in _d.replace("\\", "/").split("/")
            )
            if _explicit_targets or _alias_needs_sp:
                _c_sources = []
                for _cp, _, _ in _explicit_targets:
                    _d_src = os.path.dirname(_cp) if os.path.isfile(_cp) else _cp
                    if _d_src and _d_src not in _c_sources:
                        _c_sources.append(_d_src)
                for _ad in _alias_dirs:
                    if _ad not in _c_sources:
                        _c_sources.append(_ad)
                if _root_real not in _c_sources:
                    _c_sources.append(_root_real)
                _needs_sp = any(
                    _seg in ("site-packages", "dist-packages")
                    for _d in _c_sources
                    for _seg in _d.replace("\\", "/").split("/")
                )
                if _c_sources and not (_has_unanchored_alias and not _needs_sp):
                    _cov_kwargs["source"] = _c_sources
            import warnings as _warnings
            with _warnings.catch_warnings():
                _warnings.simplefilter("ignore")
                _cov_obj = _cov_mod.Coverage(**_cov_kwargs)
                _cov_obj.start()
        except Exception:
            _cov_obj = None
    if not _mon_ok and _cov_obj is None:
        def _st_trace(frame, event, _arg):
            if event != "call":
                return None
            rel = _to_rel(frame.f_code.co_filename)
            if not rel:
                return None
            _reached.add(rel)
            if not _subproc_cov:
                return None
            if _cov_rel_prefixes and not any(
                rel == _p or rel.startswith(_p + "/") for _p in _cov_rel_prefixes
            ):
                return None
            ls = _lines.get(rel)
            if ls is None:
                ls = set()
                _lines[rel] = ls
            if _subproc_branch:
                bs = _branches.get(rel)
                if bs is None:
                    bs = set()
                    _branches[rel] = bs
                prev_ln = [None]
                def _loc(fr, ev, _a):
                    if ev == "line":
                        cur = fr.f_lineno
                        ls.add(cur)
                        if prev_ln[0] is not None:
                            bs.add((prev_ln[0], cur))
                        prev_ln[0] = cur
                    elif ev == "return":
                        if prev_ln[0] is not None:
                            bs.add((prev_ln[0], -(fr.f_code.co_firstlineno or 1)))
                    return _loc
                return _loc
            def _loc_l(fr, ev, _a):
                if ev == "line":
                    ls.add(fr.f_lineno)
                return _loc_l
            return _loc_l
        sys.settrace(_st_trace)
        _used_settrace = True

    _flushed_pid = [0]

    def _collect_cov_obj():
        if _cov_obj is None:
            return
        try:
            import warnings as _warnings
            with _warnings.catch_warnings():
                _warnings.simplefilter("ignore")
                _cov_obj.stop()
                _data = _cov_obj.get_data()
            for _mf in _data.measured_files():
                _rel = _to_rel(_mf)
                if not _rel:
                    continue
                _reached.add(_rel)
                if _cov_rel_prefixes and not any(
                    _rel == _p or _rel.startswith(_p + "/") for _p in _cov_rel_prefixes
                ):
                    continue
                if _subproc_branch:
                    _raw_arcs = _data.arcs(_mf) or ()
                    if _raw_arcs:
                        _ls = _lines.setdefault(_rel, set())
                        _bs = _branches.setdefault(_rel, set())
                        for _a, _b in _raw_arcs:
                            if _a > 0:
                                _ls.add(int(_a))
                            if _b > 0:
                                _ls.add(int(_b))
                            if _a > 0 and _a != _b:
                                _bs.add((int(_a), int(_b)))
                else:
                    _raw_lns = _data.lines(_mf) or ()
                    if _raw_lns:
                        _lines.setdefault(_rel, set()).update(int(_x) for _x in _raw_lns if _x > 0)
        except Exception:
            pass

    def _flush_spool():
        _cpid = os.getpid()
        if _flushed_pid[0] == _cpid:
            return
        _sig_blocked = False
        if hasattr(_sig_boot, "pthread_sigmask"):
            try:
                _sig_boot.pthread_sigmask(_sig_boot.SIG_BLOCK, {_sig_boot.SIGTERM})
                _sig_blocked = True
            except Exception:
                pass
        try:
            if _flushed_pid[0] == _cpid:
                return
            _flushed_pid[0] = _cpid
            if _used_settrace:
                sys.settrace(None)
            _collect_cov_obj()
            if not _lines and not _reached and not _branches:
                return
            try:
                payload = marshal.dumps({
                    "test_file": _active_test,
                    "lines": {k: tuple(sorted(v)) for k, v in _lines.items()},
                    "branches": {k: tuple(sorted(v)) for k, v in _branches.items()},
                    "reached": tuple(sorted(_reached)),
                })
                base = os.path.join(_spool_dir, f"spool_{_cpid}_{time.time_ns()}.marshal")
                tmp = base + ".tmp"
                with open(tmp, "wb") as f:
                    f.write(payload)
                os.replace(tmp, base)
            except Exception:
                pass
            if _mon_ok and _mon is not None:
                for _co in _code_refs:
                    try:
                        _mon.set_local_events(_tool_id, _co, 0)
                    except Exception:
                        pass
                try:
                    _mon.set_events(_tool_id, 0)
                    _mon.free_tool_id(_tool_id)
                except Exception:
                    pass
        finally:
            if _sig_blocked:
                try:
                    _sig_boot.pthread_sigmask(_sig_boot.SIG_UNBLOCK, {_sig_boot.SIGTERM})
                except Exception:
                    pass

    def _after_fork_child():
        _lines.clear()
        _branches.clear()
        _reached.clear()
        _flushed_pid[0] = 0
        sys._ryjin_subproc_cov_pid = os.getpid()
        if _cov_obj is not None:
            try:
                _cov_obj.erase()
                _cov_obj.start()
            except Exception:
                pass

    if hasattr(os, "register_at_fork"):
        try:
            os.register_at_fork(after_in_child=_after_fork_child)
        except Exception:
            pass

    _orig_os_exit = os._exit
    if not getattr(_orig_os_exit, "_ryjin_cov_wrapped", False):
        def _wrapped_os_exit(_code):
            try:
                _flush_spool()
            except Exception:
                pass
            _orig_os_exit(_code)
        _wrapped_os_exit._ryjin_cov_wrapped = True
        os._exit = _wrapped_os_exit

    try:
        if _sig_boot.getsignal(_sig_boot.SIGTERM) in (_sig_boot.SIG_DFL, None):
            def _on_sigterm(_sn, _fr):
                try:
                    _flush_spool()
                except Exception:
                    pass
                try:
                    _sig_boot.signal(_sig_boot.SIGTERM, _sig_boot.SIG_DFL)
                    os.kill(os.getpid(), _sig_boot.SIGTERM)
                except OSError:
                    os._exit(143)
            _sig_boot.signal(_sig_boot.SIGTERM, _on_sigterm)
    except Exception:
        pass

    atexit.register(_flush_spool)
'''


def _resolve_cov_rel_prefixes(root_real: str, cov_sources: list[str] | tuple[str, ...] | None) -> list[str]:
    if not cov_sources:
        return []
    prefixes: list[str] = []
    for cs in cov_sources:
        norm = str(cs).replace("\\", "/").rstrip("/")
        while norm.startswith("./"):
            norm = norm[2:]
        if norm in ("", "."):
            return []
        found_list: list[str] = []
        if os.path.isabs(cs):
            cand = _strip_win_verbatim_path(cs)
            if not os.path.exists(cand):
                return []
            found_list.append(cand)
        else:
            cand = os.path.normpath(os.path.join(root_real, *norm.split("/")))
            if os.path.exists(cand):
                found_list.append(cand)
            else:
                parts = norm.replace("/", ".").split(".")
                for base in (os.path.join(root_real, "src"), root_real):
                    p_dir = os.path.normpath(os.path.join(base, *parts))
                    if os.path.isdir(p_dir) or os.path.isfile(p_dir):
                        found_list.append(p_dir)
                    if os.path.isfile(p_dir + ".py"):
                        found_list.append(p_dir + ".py")
            if not found_list:
                return []
        for found in found_list:
            rel = _normalize_rel_posix(found, root_real).rstrip("/")
            if rel in ("", "."):
                return []
            if rel not in prefixes:
                prefixes.append(rel)
    return prefixes


_ACTIVE_COV_PTH_FILES: set[str] = set()


def _cleanup_cov_pth_files() -> None:
    for pth in list(_ACTIVE_COV_PTH_FILES):
        try:
            os.unlink(pth)
        except OSError:
            pass
        _ACTIVE_COV_PTH_FILES.discard(pth)


atexit.register(_cleanup_cov_pth_files)


def _is_pid_alive(pid: int) -> bool:
    if pid <= 0:
        return False
    if os.name == "nt":
        # On Windows, os.kill(pid, 0) sends CTRL_C_EVENT instead of probing liveness.
        try:
            import ctypes
            from ctypes import wintypes

            kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
            kernel32.OpenProcess.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
            kernel32.OpenProcess.restype = wintypes.HANDLE
            kernel32.GetExitCodeProcess.argtypes = [wintypes.HANDLE, ctypes.POINTER(wintypes.DWORD)]
            kernel32.GetExitCodeProcess.restype = wintypes.BOOL
            kernel32.CloseHandle.argtypes = [wintypes.HANDLE]
            kernel32.CloseHandle.restype = wintypes.BOOL
            handle = kernel32.OpenProcess(0x1000, False, pid)
            if not handle:
                return ctypes.get_last_error() != 87
            try:
                exit_code = wintypes.DWORD(0)
                if kernel32.GetExitCodeProcess(handle, ctypes.byref(exit_code)):
                    return exit_code.value == 259
                return True
            finally:
                kernel32.CloseHandle(handle)
        except Exception:
            return True
    try:
        os.kill(pid, 0)
        return True
    except ProcessLookupError:
        return False
    except OSError:
        return True


def _sweep_stale_cov_pth_files(sp_dir: str) -> None:
    try:
        names = os.listdir(sp_dir)
    except OSError:
        return
    for name in names:
        if not (name.startswith("zzz_ryjin_cov_") and name.endswith(".pth")):
            continue
        parts = name[:-4].split("_")
        if len(parts) < 5:
            continue
        try:
            owner_pid = int(parts[3])
        except ValueError:
            continue
        if owner_pid <= 0 or owner_pid == os.getpid():
            continue
        if not _is_pid_alive(owner_pid):
            try:
                os.unlink(os.path.join(sp_dir, name))
            except OSError:
                pass


def _install_cov_pth_file(boot_py_path: str) -> str | None:
    cands: list[str] = []
    try:
        sp = sysconfig.get_paths()
        for k in ("purelib", "platlib"):
            val = sp.get(k)
            if isinstance(val, str) and val and os.path.isdir(val):
                cands.append(val)
    except Exception:
        pass
    for entry in sys.path:
        if isinstance(entry, str) and entry and ("site-packages" in entry or "dist-packages" in entry):
            if os.path.isdir(entry):
                cands.append(entry)
    seen: set[str] = set()
    for sp_dir in cands:
        key = _canonical_fs_key(sp_dir)
        if key in seen:
            continue
        seen.add(key)
        _sweep_stale_cov_pth_files(sp_dir)
        pth_name = f"zzz_ryjin_cov_{os.getpid()}_{uuid.uuid4().hex[:8]}.pth"
        pth_path = os.path.join(sp_dir, pth_name)
        tmp_path = f"{pth_path}.tmp"
        line = (
            f"import os; _p = {boot_py_path!r}; "
            'os.path.isfile(_p) and exec(compile(open(_p, "rb").read(), _p, "exec"), '
            '{"__name__": "_ryjin_cov_boot", "__file__": _p})\n'
        )
        try:
            with open(tmp_path, "w", encoding="utf-8") as fh:
                fh.write(line)
            os.replace(tmp_path, pth_path)
            _ACTIVE_COV_PTH_FILES.add(pth_path)
            return pth_path
        except OSError:
            try:
                os.unlink(tmp_path)
            except OSError:
                pass
    return None


class _SubprocessSpoolEnv:
    _ENV_KEYS = (
        "PYTHONPATH",
        "RYJIN_COV_SPOOL_DIR",
        "RYJIN_COV_BOOT_DIR",
        "RYJIN_COV_SRC_ROOT",
        "RYJIN_SUBPROC_COV",
        "RYJIN_SUBPROC_COV_BRANCH",
        "RYJIN_COV_PATHS_JSON",
        "RYJIN_COV_ML_CACHE_DIR",
        "RYJIN_COV_REL_PREFIXES_JSON",
        "RYJIN_COV_EXPLICIT_TARGETS_JSON",
        "RYJIN_ACTIVE_TEST_FILE",
    )

    def __init__(
        self,
        root_real: str,
        enable_cov: bool,
        active: bool,
        cov_branch: bool = False,
        cov_paths: list[list[str]] | tuple[tuple[str, ...], ...] | None = None,
        cov_sources: list[str] | tuple[str, ...] | None = None,
    ) -> None:
        self.root_real = root_real
        self.enable_cov = enable_cov
        self.cov_branch = bool(enable_cov and cov_branch)
        self.cov_paths = [list(g) for g in (cov_paths or ())]
        self.cov_sources = [str(s) for s in (cov_sources or ())]
        self._compiled_cov_paths = _compile_cov_path_aliases(self.root_real, self.cov_paths)
        self.explicit_targets = _compile_explicit_cov_fs_targets(
            self.root_real, self.cov_sources, self._compiled_cov_paths
        )
        self.active = active
        self.spool_root: str | None = None
        self.spools_dir: str | None = None
        self.ml_cache_dir: str | None = None
        self._pth_path: str | None = None
        self._orig_env: dict[str, str | None] = {}

    def __enter__(self) -> _SubprocessSpoolEnv:
        if not self.active:
            return self
        self._orig_env = {k: os.environ.get(k) for k in self._ENV_KEYS}
        self.spool_root = tempfile.mkdtemp(prefix=f"ryjin_spool_{os.getpid()}_")
        _HOST_CTX.active_tmp_dirs.add(self.spool_root)
        self.spools_dir = os.path.join(self.spool_root, "spools")
        self.ml_cache_dir = os.path.join(self.spool_root, "ml")
        boot_dir = os.path.join(self.spool_root, "boot")
        os.makedirs(self.spools_dir, exist_ok=True)
        os.makedirs(self.ml_cache_dir, exist_ok=True)
        os.makedirs(boot_dir, exist_ok=True)
        cov_paths_json = json.dumps(self.cov_paths) if self.cov_paths else ""
        rel_prefixes = _resolve_cov_rel_prefixes(self.root_real, self.cov_sources)
        if rel_prefixes and self.explicit_targets:
            for _cp, rk, _it in self.explicit_targets:
                if rk and rk not in rel_prefixes:
                    rel_prefixes.append(rk)
        rel_prefixes_json = json.dumps(rel_prefixes) if rel_prefixes else ""
        explicit_json = (
            json.dumps([[cp, rk, it] for cp, rk, it in self.explicit_targets])
            if self.explicit_targets
            else ""
        )
        embedded_cfg = {
            "boot_dir": boot_dir,
            "spool_dir": self.spools_dir,
            "src_root": self.root_real,
            "subproc_cov": bool(self.enable_cov),
            "subproc_branch": bool(self.cov_branch),
            "cov_paths_json": cov_paths_json,
            "ml_cache_dir": self.ml_cache_dir,
            "cov_rel_prefixes_json": rel_prefixes_json,
            "cov_explicit_targets_json": explicit_json,
        }
        boot_py_path = os.path.join(boot_dir, "ryjin_cov_boot.py")
        boot_src = _SUBPROC_SITECUSTOMIZE_PY.replace(
            "__RYJIN_EMBEDDED_CFG__",
            repr(embedded_cfg),
            1,
        )
        with open(boot_py_path, "w", encoding="utf-8") as f:
            f.write(boot_src)
        shim_src = (
            "import importlib, os, sys\n"
            f"_bd = {boot_dir!r}\n"
            f"_bp = {boot_py_path!r}\n"
            "if _bd in sys.path:\n"
            "    sys.path.remove(_bd)\n"
            "if os.path.isfile(_bp):\n"
            '    exec(compile(open(_bp, "rb").read(), _bp, "exec"), {"__name__": "_ryjin_cov_boot", "__file__": _bp})\n'
            '_self_mod = sys.modules.pop("sitecustomize", None)\n'
            "_self_file = os.path.realpath(__file__)\n"
            "try:\n"
            '    _other = importlib.import_module("sitecustomize")\n'
            '    if getattr(_other, "__file__", None) and os.path.realpath(_other.__file__) == _self_file:\n'
            '        sys.modules["sitecustomize"] = _self_mod\n'
            "except Exception:\n"
            "    if _self_mod is not None:\n"
            '        sys.modules["sitecustomize"] = _self_mod\n'
        )
        with open(os.path.join(boot_dir, "sitecustomize.py"), "w", encoding="utf-8") as f:
            f.write(shim_src)
        self._pth_path = _install_cov_pth_file(boot_py_path) if self.enable_cov else None
        if self._pth_path is None:
            prev_pp = os.environ.get("PYTHONPATH", "")
            os.environ["PYTHONPATH"] = f"{boot_dir}{os.pathsep}{prev_pp}" if prev_pp else boot_dir
        os.environ["RYJIN_COV_SPOOL_DIR"] = self.spools_dir
        os.environ["RYJIN_COV_BOOT_DIR"] = boot_dir
        os.environ["RYJIN_COV_SRC_ROOT"] = self.root_real
        os.environ["RYJIN_SUBPROC_COV"] = "1" if self.enable_cov else "0"
        os.environ["RYJIN_SUBPROC_COV_BRANCH"] = "1" if self.cov_branch else "0"
        os.environ["RYJIN_COV_ML_CACHE_DIR"] = self.ml_cache_dir
        if cov_paths_json:
            os.environ["RYJIN_COV_PATHS_JSON"] = cov_paths_json
        else:
            os.environ.pop("RYJIN_COV_PATHS_JSON", None)
        if rel_prefixes_json:
            os.environ["RYJIN_COV_REL_PREFIXES_JSON"] = rel_prefixes_json
        else:
            os.environ.pop("RYJIN_COV_REL_PREFIXES_JSON", None)
        if explicit_json:
            os.environ["RYJIN_COV_EXPLICIT_TARGETS_JSON"] = explicit_json
        else:
            os.environ.pop("RYJIN_COV_EXPLICIT_TARGETS_JSON", None)
        return self

    def merge_into(
        self,
        cov_out: dict[str, set[int]],
        dyn_reach_out: dict[str, set[str]],
        branch_arcs_out: dict[str, set[tuple[int, int]]] | None = None,
    ) -> None:
        if not self.active or not self.spools_dir or not os.path.isdir(self.spools_dir):
            return
        for name in os.listdir(self.spools_dir):
            if not (name.startswith("spool_") and name.endswith(".marshal")):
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
                    if rel and (
                        _is_rel_in_explicit_cov_targets(rel, self.explicit_targets)
                        or not _is_excluded_rel_parts(rel)
                    ):
                        cov_out.setdefault(rel, set()).update(int(x) for x in lns)
            raw_branches = data.get("branches") or {}
            if self.cov_branch and branch_arcs_out is not None and isinstance(raw_branches, dict):
                for raw_path, arcs in raw_branches.items():
                    rel = _normalize_rel_posix(str(raw_path), self.root_real)
                    if rel and (
                        _is_rel_in_explicit_cov_targets(rel, self.explicit_targets)
                        or not _is_excluded_rel_parts(rel)
                    ):
                        bset = branch_arcs_out.setdefault(rel, set())
                        for arc in arcs:
                            if isinstance(arc, (list, tuple)) and len(arc) == 2:
                                bset.add((int(arc[0]), int(arc[1])))
            raw_reached = data.get("reached") or ()
            if test_file and not _is_excluded_rel_parts(test_file):
                for raw_path in raw_reached:
                    rel = _normalize_rel_posix(str(raw_path), self.root_real)
                    if rel and not _is_excluded_rel_parts(rel) and not _is_test_rel_path(rel):
                        dyn_reach_out.setdefault(rel, set()).add(test_file)

    def __exit__(self, *_: Any) -> None:
        if not self.active:
            return
        if self._pth_path is not None:
            try:
                os.unlink(self._pth_path)
            except OSError:
                pass
            _ACTIVE_COV_PTH_FILES.discard(self._pth_path)
            self._pth_path = None
        for k, v in self._orig_env.items():
            if v is None:
                os.environ.pop(k, None)
            else:
                os.environ[k] = v
        if self.spool_root:
            _HOST_CTX.active_tmp_dirs.discard(self.spool_root)
            if os.path.isdir(self.spool_root):
                shutil.rmtree(self.spool_root, ignore_errors=True)


def _normalize_cov_hits(
    raw_cov: dict[str, set[int]],
    root_real: str,
    cov_sources: list[str] | tuple[str, ...] | None = None,
    cov_paths: list[list[str]] | tuple[tuple[str, ...], ...] | None = None,
) -> dict[str, list[int]]:
    compiled_paths = _compile_cov_path_aliases(root_real, cov_paths)
    explicit_targets = _compile_explicit_cov_fs_targets(root_real, cov_sources, compiled_paths)
    merged: dict[str, set[int]] = {}
    for raw_fn, lines in raw_cov.items():
        if not lines:
            continue
        rel = _normalize_rel_posix(raw_fn, root_real)
        if not rel:
            continue
        if not _is_rel_in_explicit_cov_targets(rel, explicit_targets):
            if os.path.isabs(rel) or _is_excluded_rel_parts(rel):
                continue
        merged.setdefault(rel, set()).update(lines)
    return {k: sorted(v) for k, v in sorted(merged.items())}


def _normalize_branch_arcs(
    raw_arcs: dict[str, set[tuple[int, int]]],
    root_real: str,
    cov_sources: list[str] | tuple[str, ...] | None = None,
    cov_paths: list[list[str]] | tuple[tuple[str, ...], ...] | None = None,
) -> dict[str, list[list[int]]]:
    compiled_paths = _compile_cov_path_aliases(root_real, cov_paths)
    explicit_targets = _compile_explicit_cov_fs_targets(root_real, cov_sources, compiled_paths)
    merged: dict[str, set[tuple[int, int]]] = {}
    for raw_fn, arcs in raw_arcs.items():
        if not arcs:
            continue
        rel = _normalize_rel_posix(raw_fn, root_real)
        if not rel:
            continue
        if not _is_rel_in_explicit_cov_targets(rel, explicit_targets):
            if os.path.isabs(rel) or _is_excluded_rel_parts(rel):
                continue
        merged.setdefault(rel, set()).update(arcs)
    return {
        k: [[a, b] for (a, b) in sorted(v)]
        for k, v in sorted(merged.items())
    }


def _normalize_dyn_reach(raw_reach: dict[str, set[str]]) -> dict[str, list[str]]:
    return {k: sorted(v) for k, v in sorted(raw_reach.items()) if v}


def _load_unit_durations_with_mtime(root: Path) -> tuple[dict[str, float], int]:
    p = root / ".ryjin_cache" / "durations_v1.json"
    if not p.is_file():
        return {}, 0
    try:
        mtime_ns = p.stat().st_mtime_ns
    except OSError:
        mtime_ns = 0
    try:
        data = json.loads(p.read_text(encoding="utf-8"))
        if isinstance(data, dict):
            durs = {
                str(k): float(v)
                for k, v in data.items()
                if isinstance(v, (int, float)) and v >= 0.0
            }
            return durs, mtime_ns
    except Exception:
        pass
    return {}, mtime_ns


def _durations_file_mtime_ns(root: Path) -> int:
    p = root / ".ryjin_cache" / "durations_v1.json"
    try:
        return p.stat().st_mtime_ns if p.is_file() else 0
    except OSError:
        return 0


_FIXED_PORT_SERVER_NAMES = frozenset({
    "bind",
    "create_server",
    "make_server",
    "run_simple",
    "HTTPServer",
    "ThreadingHTTPServer",
    "TCPServer",
    "UDPServer",
    "ThreadingTCPServer",
    "ThreadingUDPServer",
    "WSGIServer",
    "DualStackServer",
    "BaseServer",
    "BaseWSGIServer",
    "TCPSite",
    "AppRunner",
    "socketserver",
})

_FIXED_PORT_SERVER_MRO_MATCHES = (
    ("uvicorn.server", "Server"),
    ("uvicorn.config", "Config"),
    ("uvicorn.", "Server"),
    ("uvicorn.", "Config"),
    ("socketserver", "BaseServer"),
    ("http.server", "HTTPServer"),
    ("wsgiref.simple_server", "WSGIServer"),
    ("aiohttp.web_runner", "TCPSite"),
    ("aiohttp.web_runner", "AppRunner"),
    ("aiohttp.web_runner", "BaseSite"),
    ("tornado.httpserver", "HTTPServer"),
    ("tornado.tcpserver", "TCPServer"),
    ("werkzeug.serving", "BaseWSGIServer"),
    ("hypercorn.config", "Config"),
    ("hypercorn.", "Server"),
    ("daphne.server", "Server"),
    ("gunicorn.", "BaseApplication"),
    ("granian.", "Granian"),
)

_FIXED_PORT_SERVER_CALLABLE_MODULES = (
    "uvicorn.",
    "hypercorn.",
    "werkzeug.serving",
    "wsgiref.simple_server",
    "aiohttp.web",
    "daphne.",
    "granian.",
)

_FIXED_PORT_SERVER_CALLABLE_NAMES = frozenset({
    "run",
    "serve",
    "make_server",
    "run_simple",
    "run_app",
})

_EPHEMERAL_PORT_ARG_NAMES = frozenset({
    "unused_tcp_port",
    "unused_tcp_port_factory",
    "unused_udp_port",
    "unused_udp_port_factory",
    "unused_port",
    "free_port",
})


def _type_is_network_server_or_config(cls: type) -> bool:
    for base in getattr(cls, "__mro__", ()):
        bmod = getattr(base, "__module__", "") or ""
        bname = getattr(base, "__name__", "") or ""
        for mod_pat, cls_name in _FIXED_PORT_SERVER_MRO_MATCHES:
            if bname == cls_name and (
                bmod == mod_pat or (mod_pat.endswith(".") and bmod.startswith(mod_pat))
            ):
                return True
    return False


def _is_fixed_port_bind_value(val: Any) -> bool:
    if isinstance(val, int) and not isinstance(val, bool):
        return 1 <= val <= 65535
    if (
        isinstance(val, tuple)
        and len(val) == 2
        and isinstance(val[0], (str, bytes))
        and isinstance(val[1], int)
        and not isinstance(val[1], bool)
    ):
        return 1 <= val[1] <= 65535
    if isinstance(val, str) and ":" in val:
        tail = val.rsplit(":", 1)[1].strip()
        if tail.isdigit():
            p = int(tail)
            return 1 <= p <= 65535
        return False
    if isinstance(val, (list, tuple)):
        return any(_is_fixed_port_bind_value(elem) for elem in val)
    return False


def _is_ephemeral_bind_value(val: Any) -> bool:
    if isinstance(val, int) and not isinstance(val, bool):
        return val == 0
    if (
        isinstance(val, tuple)
        and len(val) == 2
        and isinstance(val[0], (str, bytes))
        and isinstance(val[1], int)
        and not isinstance(val[1], bool)
    ):
        return val[1] == 0
    if isinstance(val, str) and ":" in val:
        tail = val.rsplit(":", 1)[1].strip()
        return tail == "0"
    if isinstance(val, (list, tuple)):
        return any(_is_ephemeral_bind_value(elem) for elem in val)
    return False


def _callable_has_default_fixed_port(callable_obj: Any) -> bool:
    fn = getattr(callable_obj, "__init__", None) if isinstance(callable_obj, type) else callable_obj
    fn = getattr(fn, "__func__", fn)
    code = getattr(fn, "__code__", None)
    if not isinstance(code, types.CodeType):
        return False
    defaults = getattr(fn, "__defaults__", None) or ()
    varnames = getattr(code, "co_varnames", ()) or ()
    offset = code.co_argcount - len(defaults)
    for idx, dval in enumerate(defaults):
        pos = offset + idx
        if 0 <= pos < len(varnames) and varnames[pos] in ("port", "bind"):
            if _is_fixed_port_bind_value(dval):
                return True
    kwdefaults = getattr(fn, "__kwdefaults__", None) or {}
    for pname in ("port", "bind"):
        if pname in kwdefaults and _is_fixed_port_bind_value(kwdefaults[pname]):
            return True
    return False


def _scan_code_port_bytecode(co: types.CodeType) -> tuple[bool, bool]:
    """Detect explicit fixed or ephemeral-zero port arguments in bytecode across Python 3.10-3.14+."""
    explicit_fixed = False
    ephemeral_zero = False
    unknown = object()
    stack: list[Any] = []
    local_vals: dict[str, Any] = {}
    pending_kwnames: tuple[Any, ...] | None = None

    def _inspect_kw_pair(kname: Any, kval: Any) -> None:
        nonlocal explicit_fixed, ephemeral_zero
        if kname == "port":
            if isinstance(kval, int) and not isinstance(kval, bool):
                if kval == 0:
                    ephemeral_zero = True
                elif 1 <= kval <= 65535:
                    explicit_fixed = True
        elif kname == "bind":
            if _is_fixed_port_bind_value(kval):
                explicit_fixed = True
            if _is_ephemeral_bind_value(kval):
                ephemeral_zero = True

    try:
        instrs = list(dis.get_instructions(co))
    except Exception:
        return False, False

    for idx, instr in enumerate(instrs):
        op = instr.opname
        argval = instr.argval
        if op in ("LOAD_CONST", "LOAD_SMALL_INT"):
            stack.append(argval)
        elif op in (
            "LOAD_FAST",
            "LOAD_FAST_BORROW",
            "LOAD_FAST_CHECK",
            "LOAD_FAST_AND_CLEAR",
            "LOAD_NAME",
            "LOAD_DEREF",
        ):
            stack.append(local_vals.get(argval, unknown) if isinstance(argval, str) else unknown)
        elif op in ("LOAD_FAST_LOAD_FAST", "LOAD_FAST_BORROW_LOAD_FAST_BORROW"):
            if isinstance(argval, tuple) and len(argval) == 2:
                stack.append(local_vals.get(argval[0], unknown))
                stack.append(local_vals.get(argval[1], unknown))
            else:
                stack.extend((unknown, unknown))
        elif op in ("STORE_FAST", "STORE_NAME", "STORE_DEREF"):
            val = stack.pop() if stack else unknown
            if isinstance(argval, str):
                if val is unknown:
                    local_vals.pop(argval, None)
                else:
                    local_vals[argval] = val
        elif op == "STORE_ATTR":
            if len(stack) >= 2:
                _obj = stack.pop()
                val = stack.pop()
                if argval in ("port", "bind"):
                    _inspect_kw_pair(argval, val)
            else:
                stack.clear()
        elif op in ("BUILD_TUPLE", "BUILD_LIST"):
            count = instr.arg if isinstance(instr.arg, int) and instr.arg >= 0 else 0
            if count > 0 and len(stack) >= count:
                elems = tuple(stack[-count:])
                del stack[-count:]
                if op == "BUILD_TUPLE" and count == 2:
                    host_elem, port_elem = elems
                    if isinstance(port_elem, int) and not isinstance(port_elem, bool):
                        if isinstance(host_elem, (str, bytes)):
                            if port_elem == 0:
                                ephemeral_zero = True
                            elif 1 <= port_elem <= 65535:
                                explicit_fixed = True
                        elif host_elem is unknown:
                            next_op = instrs[idx + 1].opname if idx + 1 < len(instrs) else ""
                            if next_op not in ("YIELD_VALUE", "RETURN_VALUE"):
                                if port_elem == 0:
                                    ephemeral_zero = True
                                elif 1 <= port_elem <= 65535:
                                    explicit_fixed = True
                stack.append(elems)
            else:
                stack.append(unknown)
        elif op == "KW_NAMES":
            if isinstance(argval, tuple):
                pending_kwnames = argval
            elif isinstance(instr.arg, int) and 0 <= instr.arg < len(co.co_consts):
                const_kw = co.co_consts[instr.arg]
                pending_kwnames = const_kw if isinstance(const_kw, tuple) else None
            else:
                pending_kwnames = None
        elif op in ("CALL_KW", "CALL_FUNCTION_KW"):
            kwnames = stack.pop() if stack else None
            if isinstance(kwnames, tuple) and kwnames and all(isinstance(k, str) for k in kwnames):
                tail = min(len(stack), len(kwnames))
                if tail > 0:
                    for kname, kval in zip(kwnames[-tail:], stack[-tail:]):
                        _inspect_kw_pair(kname, kval)
            argc = instr.arg if isinstance(instr.arg, int) and instr.arg >= 0 else 0
            pop_n = min(len(stack), argc + 1)
            if pop_n > 0:
                del stack[-pop_n:]
            stack.append(unknown)
            pending_kwnames = None
        elif op in ("CALL", "CALL_FUNCTION", "CALL_METHOD"):
            if (
                pending_kwnames is not None
                and pending_kwnames
                and all(isinstance(k, str) for k in pending_kwnames)
            ):
                tail = min(len(stack), len(pending_kwnames))
                if tail > 0:
                    for kname, kval in zip(pending_kwnames[-tail:], stack[-tail:]):
                        _inspect_kw_pair(kname, kval)
            argc = instr.arg if isinstance(instr.arg, int) and instr.arg >= 0 else 0
            pop_n = min(len(stack), argc + 1)
            if pop_n > 0:
                del stack[-pop_n:]
            stack.append(unknown)
            pending_kwnames = None
        elif op in ("BINARY_SUBSCR", "BINARY_OP"):
            if len(stack) >= 2:
                del stack[-2:]
            else:
                stack.clear()
            stack.append(unknown)
        elif op == "LOAD_GLOBAL":
            stack.append(unknown)
        elif op in ("LOAD_ATTR", "LOAD_SUPER_ATTR", "LOAD_METHOD"):
            if stack:
                stack[-1] = unknown
            else:
                stack.append(unknown)
        elif op in ("POP_TOP", "RETURN_VALUE", "RETURN_CONST"):
            if op == "POP_TOP" and stack:
                stack.pop()
            else:
                stack.clear()
            pending_kwnames = None
        elif op.startswith(("JUMP_", "POP_JUMP_", "FOR_ITER", "END_")):
            stack.clear()
            pending_kwnames = None

    return explicit_fixed, ephemeral_zero


def _fn_has_fixed_port_server(fn: Any) -> bool:
    root_code = getattr(fn, "__code__", None)
    if not isinstance(root_code, types.CodeType):
        return False
    root_globals = getattr(fn, "__globals__", None)
    fn_module = getattr(fn, "__module__", None)
    seen_codes: set[int] = set()
    seen_funcs: set[int] = {id(fn)}
    stack: list[tuple[types.CodeType, dict[str, Any]]] = [
        (root_code, root_globals if isinstance(root_globals, dict) else {})
    ]
    has_server_name = False
    has_explicit_fixed_port = False
    has_default_fixed_port = False
    has_ephemeral_zero = False

    root_arg_count = root_code.co_argcount + root_code.co_kwonlyargcount
    for arg_name in (getattr(root_code, "co_varnames", ()) or ())[:root_arg_count]:
        if arg_name in _EPHEMERAL_PORT_ARG_NAMES or ("unused" in arg_name and "port" in arg_name):
            has_ephemeral_zero = True

    def _scan_val(val: Any, g_dict: dict[str, Any], depth: int, from_const: bool) -> None:
        nonlocal has_server_name, has_explicit_fixed_port, has_default_fixed_port, has_ephemeral_zero
        if depth > 3:
            return
        if isinstance(val, types.CodeType):
            if id(val) not in seen_codes and len(seen_codes) + len(stack) < 16:
                stack.append((val, g_dict))
            return
        if isinstance(val, type):
            if _type_is_network_server_or_config(val):
                has_server_name = True
                if _callable_has_default_fixed_port(val):
                    has_default_fixed_port = True
            if (
                fn_module is not None
                and getattr(val, "__module__", None) == fn_module
                and id(val) not in seen_funcs
            ):
                seen_funcs.add(id(val))
                if _callable_has_default_fixed_port(val):
                    has_default_fixed_port = True
                cls_dict = getattr(val, "__dict__", None) or {}
                for mname in ("__init__", "run", "serve", "start", "startup", "bind"):
                    raw_m = cls_dict.get(mname)
                    if isinstance(raw_m, (staticmethod, classmethod)):
                        raw_m = raw_m.__func__
                    if isinstance(raw_m, types.FunctionType):
                        _scan_val(raw_m, g_dict, depth + 1, False)
            return
        if isinstance(val, types.FunctionType):
            vmod = getattr(val, "__module__", None) or ""
            if (
                fn_module is not None
                and vmod == fn_module
                and id(val) not in seen_funcs
                and len(seen_codes) + len(stack) < 16
            ):
                seen_funcs.add(id(val))
                f_code = getattr(val, "__code__", None)
                f_glob = getattr(val, "__globals__", None)
                if isinstance(f_code, types.CodeType):
                    stack.append((f_code, f_glob if isinstance(f_glob, dict) else g_dict))
                for d in getattr(val, "__defaults__", None) or ():
                    _scan_val(d, g_dict, depth + 1, False)
                for d in (getattr(val, "__kwdefaults__", None) or {}).values():
                    _scan_val(d, g_dict, depth + 1, False)
                for cell in getattr(val, "__closure__", None) or ():
                    try:
                        _scan_val(cell.cell_contents, g_dict, depth + 1, False)
                    except ValueError:
                        pass
            elif (
                getattr(val, "__name__", "") in _FIXED_PORT_SERVER_CALLABLE_NAMES
                and any(vmod.startswith(p) for p in _FIXED_PORT_SERVER_CALLABLE_MODULES)
            ):
                has_server_name = True
                if _callable_has_default_fixed_port(val):
                    has_default_fixed_port = True
            return
        if (
            isinstance(val, tuple)
            and len(val) == 2
            and isinstance(val[0], (str, bytes))
            and isinstance(val[1], int)
            and not isinstance(val[1], bool)
        ):
            if val[1] == 0:
                has_ephemeral_zero = True
            elif 1 <= val[1] <= 65535:
                has_explicit_fixed_port = True
            return
        if isinstance(val, int) and not isinstance(val, bool):
            if not from_const:
                if val == 0:
                    has_ephemeral_zero = True
                elif 1 <= val <= 65535:
                    has_explicit_fixed_port = True
            return
        if isinstance(val, (tuple, list, frozenset, set)):
            for elem in val:
                _scan_val(elem, g_dict, depth + 1, from_const)

    base_glob = root_globals if isinstance(root_globals, dict) else {}
    for d in getattr(fn, "__defaults__", None) or ():
        _scan_val(d, base_glob, 0, False)
    for d in (getattr(fn, "__kwdefaults__", None) or {}).values():
        _scan_val(d, base_glob, 0, False)
    for cell in getattr(fn, "__closure__", None) or ():
        try:
            _scan_val(cell.cell_contents, base_glob, 0, False)
        except ValueError:
            pass

    while stack:
        co, g_dict = stack.pop()
        if id(co) in seen_codes or len(seen_codes) >= 16:
            continue
        seen_codes.add(id(co))
        names = getattr(co, "co_names", ()) or ()
        if any(n in _FIXED_PORT_SERVER_NAMES for n in names):
            has_server_name = True
        bc_fixed, bc_zero = _scan_code_port_bytecode(co)
        if bc_fixed:
            has_explicit_fixed_port = True
        if bc_zero:
            has_ephemeral_zero = True
        for n in names:
            if n in g_dict:
                _scan_val(g_dict[n], g_dict, 0, False)
        for c in getattr(co, "co_consts", ()) or ():
            _scan_val(c, g_dict, 0, True)

    if not has_server_name:
        return False
    if has_explicit_fixed_port:
        return True
    if has_ephemeral_zero:
        return False
    return bool(has_default_fixed_port or not has_ephemeral_zero)


def _is_fixed_port_session_fixture(fd: Any) -> bool:
    fn = getattr(fd, "func", None)
    visited: set[int] = set()
    while fn is not None and id(fn) not in visited:
        visited.add(id(fn))
        if _fn_has_fixed_port_server(fn):
            return True
        fn = getattr(fn, "__wrapped__", None)
    return False


def _is_first_party_conftest_hookimpl(impl: Any, root_real: str) -> bool:
    pname = impl.plugin_name or ""
    fmod = getattr(impl.function, "__module__", "") or ""
    if pname.startswith("_pytest.") or fmod.startswith("_pytest.") or pname in BUILTIN_SAFE_PLUGINS:
        return False
    plug = getattr(impl, "plugin", None)
    if getattr(plug, "_ryjin_internal_token", None) is _INTERNAL_PLUGIN_TOKEN:
        return False
    raw_file = getattr(plug, "__file__", None)
    if not raw_file:
        code = getattr(impl.function, "__code__", None)
        raw_file = getattr(code, "co_filename", None) if code is not None else None
    if not raw_file or not isinstance(raw_file, str):
        return False
    if os.path.basename(raw_file) != "conftest.py":
        return False
    try:
        real_file = os.path.realpath(raw_file)
        if os.path.commonpath([root_real, real_file]) != root_real:
            return False
        rel_parts = Path(real_file).relative_to(root_real).parts
    except (OSError, ValueError):
        return False
    if any(p in ("site-packages", "dist-packages", ".venv", "venv") for p in rel_parts):
        return False
    return True


def _get_hook_impls(cfg: Any, hname: str) -> list[Any]:
    pm_hook = getattr(getattr(cfg, "pluginmanager", None), "hook", None)
    for relay in (pm_hook, getattr(cfg, "hook", None)):
        if relay is None:
            continue
        caller = getattr(relay, hname, None)
        get_impls = getattr(caller, "get_hookimpls", None)
        if callable(get_impls):
            return list(get_impls())
    return []


def _has_conftest_hook(cfg: Any, hname: str, root_real: str) -> bool:
    return any(
        _is_first_party_conftest_hookimpl(impl, root_real)
        for impl in _get_hook_impls(cfg, hname)
    )


def _call_hookimpl_with_avail(impl: Any, avail: dict[str, Any]) -> Any:
    pos_args = [avail[a] for a in getattr(impl, "argnames", ()) if a in avail]
    kw_args = {a: avail[a] for a in getattr(impl, "kwargnames", ()) if a in avail}
    return impl.function(*pos_args, **kw_args)


def _collect_report_header_lines(cfg: Any, root_real: str) -> list[str]:
    impls = [
        impl
        for impl in _get_hook_impls(cfg, "pytest_report_header")
        if _is_first_party_conftest_hookimpl(impl, root_real)
    ]
    if not impls:
        return []
    inv_params = getattr(cfg, "invocation_params", None)
    start_path = getattr(inv_params, "dir", None) or Path(root_real)
    startdir = getattr(cfg, "invocation_dir", start_path)
    avail = {
        "config": cfg,
        "start_path": start_path,
        "startdir": startdir,
    }
    lines: list[str] = []
    for impl in reversed(impls):
        try:
            res = _call_hookimpl_with_avail(impl, avail)
        except Exception:
            continue
        if res is None:
            continue
        if isinstance(res, str):
            lines.extend(res.splitlines() if "\n" in res else [res])
        elif isinstance(res, (list, tuple)):
            for item in res:
                if item is None:
                    continue
                text = str(item)
                lines.extend(text.splitlines() if "\n" in text else [text])
        else:
            text = str(res)
            lines.extend(text.splitlines() if "\n" in text else [text])
    return lines


class _RyjinTerminalSummaryShim:
    """Lightweight TerminalReporter shim for first-party conftest pytest_terminal_summary hooks."""

    def __init__(
        self,
        config: Any,
        *,
        passed: int = 0,
        failed: int = 0,
        skipped: int = 0,
        failures: list[dict[str, Any]] | None = None,
    ) -> None:
        self.config = config
        self.verbosity = 0
        self.showfspath = False
        self._lines: list[str] = []
        self._buf: list[str] = []
        self.stats: dict[str, list[Any]] = {
            "passed": [None] * max(0, int(passed)),
            "failed": list(failures or ()) if failures else [None] * max(0, int(failed)),
            "skipped": [None] * max(0, int(skipped)),
            "error": [],
            "xfailed": [],
            "xpassed": [],
        }

    def _flush_buf(self) -> None:
        if self._buf:
            self._lines.append("".join(self._buf))
            self._buf.clear()

    def write(self, content: Any, *, flush: bool = False, **markup: Any) -> None:
        text = str(content)
        if not text:
            return
        if "\n" not in text:
            self._buf.append(text)
            return
        parts = text.split("\n")
        self._buf.append(parts[0])
        self._flush_buf()
        for mid in parts[1:-1]:
            self._lines.append(mid)
        if parts[-1]:
            self._buf.append(parts[-1])

    def write_line(self, line: Any, **markup: Any) -> None:
        self._flush_buf()
        text = str(line)
        if "\n" in text:
            self._lines.extend(text.splitlines())
        else:
            self._lines.append(text)

    def ensure_newline(self) -> None:
        self._flush_buf()

    def section(self, title: Any, sep: str = "=", **kw: Any) -> None:
        self._flush_buf()
        title_str = str(title).strip()
        if title_str:
            self._lines.append(f"{sep * 3} {title_str} {sep * 3}")
        else:
            self._lines.append(sep * 20)

    def write_sep(self, sep: str, title: Any = None, **markup: Any) -> None:
        if title:
            self.section(title, sep=sep)
        else:
            self._flush_buf()
            self._lines.append(sep * 20)

    def get_lines(self) -> list[str]:
        self._flush_buf()
        return list(self._lines)


def _collect_terminal_summary_lines(
    cfg: Any,
    root_real: str,
    *,
    passed: int = 0,
    failed: int = 0,
    skipped: int = 0,
    failures: list[dict[str, Any]] | None = None,
    exitstatus: int | None = None,
) -> list[str]:
    impls = [
        impl
        for impl in _get_hook_impls(cfg, "pytest_terminal_summary")
        if _is_first_party_conftest_hookimpl(impl, root_real)
    ]
    if not impls:
        return []
    if exitstatus is None:
        if failed > 0:
            code_val = 1
        elif passed == 0 and skipped == 0:
            code_val = 5
        else:
            code_val = 0
    else:
        code_val = int(exitstatus)
    try:
        import pytest as _pt_mod
        eff_exitstatus: Any = _pt_mod.ExitCode(code_val)
    except Exception:
        eff_exitstatus = code_val
    shim = _RyjinTerminalSummaryShim(
        cfg,
        passed=passed,
        failed=failed,
        skipped=skipped,
        failures=failures,
    )
    avail = {
        "terminalreporter": shim,
        "exitstatus": eff_exitstatus,
        "config": cfg,
    }
    for impl in reversed(impls):
        try:
            _call_hookimpl_with_avail(impl, avail)
        except Exception:
            continue
    return shim.get_lines()


def _xdist_group_name(it: Any) -> str | None:
    get_mk = getattr(it, "get_closest_marker", None)
    if get_mk is None:
        return None
    xg_mk = get_mk("xdist_group")
    if xg_mk is None:
        return None
    xg_raw = xg_mk.kwargs.get("name")
    if xg_raw is None and xg_mk.args:
        xg_raw = xg_mk.args[0]
    return str(xg_raw) if xg_raw is not None else "default"


def _extract_param_id(nodeid: str) -> str | None:
    if not nodeid.endswith("]"):
        return None
    pos = nodeid.rfind("[")
    if pos == -1:
        return None
    return nodeid[pos + 1 : -1]


def _base_fn_key(rel_it: str, nodeid: str) -> str:
    after_file = nodeid.split("::", 1)[1] if "::" in nodeid else nodeid
    base = after_file.split("[", 1)[0]
    return f"fn::{rel_it}::{base}"


def _coalesce_param_affinity(idxs: list[int], item_nodeids: list[str] | None) -> list[int]:
    if not item_nodeids or len(idxs) <= 2:
        return list(idxs)
    by_pid: dict[str, list[int]] = {}
    untagged: list[int] = []
    for i in idxs:
        pid = _extract_param_id(item_nodeids[i])
        if pid is not None:
            by_pid.setdefault(pid, []).append(i)
        else:
            untagged.append(i)
    if len(by_pid) <= 1 or len(by_pid) == len(idxs):
        return list(idxs)
    out: list[int] = []
    for grp in by_pid.values():
        out.extend(grp)
    out.extend(untagged)
    return out


_CI_SHARD_WEIGHTS_CACHE: dict[
    str,
    tuple[int, dict[str, float], dict[str, float], dict[str, float]],
] = {}


def _load_ci_shard_weight_hints(
    root: Path,
) -> tuple[dict[str, float], dict[str, float], dict[str, float]]:
    hint_path = root / "scripts" / "ci_shard_weights.json"
    try:
        st = hint_path.stat()
    except OSError:
        return {}, {}, {}
    if not stat.S_ISREG(st.st_mode):
        return {}, {}, {}
    cache_key = str(hint_path)
    mtime_ns = st.st_mtime_ns
    cached = _CI_SHARD_WEIGHTS_CACHE.get(cache_key)
    if cached is not None and cached[0] == mtime_ns:
        return cached[1], cached[2], cached[3]

    def _norm_hint_rel(raw_p: str) -> str:
        s = raw_p.replace("\\", "/")
        while s.startswith("./"):
            s = s[2:]
        return s

    hint_file_ms: dict[str, float] = {}
    hint_fn_ms: dict[str, float] = {}
    hint_slow_node_ms: dict[str, float] = {}
    try:
        raw = json.loads(hint_path.read_text(encoding="utf-8"))
        if isinstance(raw, dict) and raw.get("version") == 4 and isinstance(raw.get("profiles"), dict):
            profiles = raw["profiles"]
            py_key = f"{sys.version_info.major}.{sys.version_info.minor}"
            prof: Any = profiles.get(py_key)
            if not isinstance(prof, dict) and os.name == "nt":
                prof = profiles.get("windows")
            if not isinstance(prof, dict) and sys.platform == "darwin":
                prof = profiles.get("macos")
            if not isinstance(prof, dict):
                prof = profiles.get("3.14")
            if not isinstance(prof, dict):
                for cand in profiles.values():
                    if isinstance(cand, dict):
                        prof = cand
                        break
            if isinstance(prof, dict):
                raw_files = prof.get("files")
                if isinstance(raw_files, dict):
                    for k_raw, v_ms in raw_files.items():
                        if (
                            isinstance(k_raw, str)
                            and isinstance(v_ms, (int, float))
                            and not isinstance(v_ms, bool)
                            and float(v_ms) > 0.0
                        ):
                            norm_rel = _norm_hint_rel(k_raw)
                            if norm_rel:
                                hint_file_ms[norm_rel] = float(v_ms)
                node_file_totals: dict[str, float] = {}
                raw_nodes = prof.get("nodes")
                if isinstance(raw_nodes, dict):
                    for k_raw, v_ms in raw_nodes.items():
                        if (
                            isinstance(k_raw, str)
                            and "::" in k_raw
                            and isinstance(v_ms, (int, float))
                            and not isinstance(v_ms, bool)
                            and float(v_ms) > 0.0
                        ):
                            file_part, rest = k_raw.split("::", 1)
                            norm_file = _norm_hint_rel(file_part)
                            base_rest = rest.split("[", 1)[0]
                            if norm_file and base_rest:
                                fn_k = f"fn::{norm_file}::{base_rest}"
                                val_ms = float(v_ms)
                                hint_fn_ms[fn_k] = hint_fn_ms.get(fn_k, 0.0) + val_ms
                                node_file_totals[norm_file] = node_file_totals.get(norm_file, 0.0) + val_ms
                for norm_file, tot_ms in node_file_totals.items():
                    if norm_file not in hint_file_ms and tot_ms > 0.0:
                        hint_file_ms[norm_file] = tot_ms
                raw_slow = prof.get("slow")
                if isinstance(raw_slow, dict):
                    for k_raw, v_ms in raw_slow.items():
                        if (
                            isinstance(k_raw, str)
                            and "::" in k_raw
                            and isinstance(v_ms, (int, float))
                            and not isinstance(v_ms, bool)
                            and float(v_ms) > 0.0
                        ):
                            file_part, rest = k_raw.split("::", 1)
                            norm_file = _norm_hint_rel(file_part)
                            if norm_file and rest:
                                hint_slow_node_ms[f"{norm_file}::{rest}"] = float(v_ms)
        elif isinstance(raw, dict) and isinstance(raw.get("files"), dict):
            for k_raw, v_sec in raw["files"].items():
                if (
                    isinstance(k_raw, str)
                    and isinstance(v_sec, (int, float))
                    and not isinstance(v_sec, bool)
                    and float(v_sec) > 0.0
                ):
                    norm_rel = _norm_hint_rel(k_raw)
                    if norm_rel:
                        hint_file_ms[norm_rel] = float(v_sec) * 1000.0
    except Exception:
        return {}, {}, {}
    _CI_SHARD_WEIGHTS_CACHE[cache_key] = (mtime_ns, hint_file_ms, hint_fn_ms, hint_slow_node_ms)
    return hint_file_ms, hint_fn_ms, hint_slow_node_ms


def _partition_fine_lpt_units(
    root: Path,
    item_paths_rel: list[str],
    file_counts: dict[str, int],
    item_is_async: list[bool],
    locked_rel_set: set[str],
    stateful_buckets_list: list[list[int]],
    stateless_cls_list: list[list[int]],
    free_by_file_list: list[list[int]],
    sym_units: list[tuple[str, Any, int]],
    w_eff: int,
    dominant_thresh: int,
    front_units: list[tuple[str, Any]] | None = None,
    item_nodeids: list[str] | None = None,
    item_xgroups: list[str | None] | None = None,
    hermetic_async_set: frozenset[str] = frozenset(),
    async_io_concurrency: int = 1,
) -> tuple[list[tuple[str, Any]], int]:
    durations, dur_mtime_ns = _load_unit_durations_with_mtime(root)
    std_total = (
        sum(len(v) for v in stateful_buckets_list)
        + sum(len(v) for v in stateless_cls_list)
        + sum(len(v) for v in free_by_file_list)
    )
    target_chunks = max(16, min(128, 8 * w_eff))
    total_buckets = (
        len(stateful_buckets_list)
        + len(stateless_cls_list)
        + len(free_by_file_list)
        + len(sym_units)
        + len(front_units or ())
    )
    need_intra_bucket_split = w_eff > 1 and total_buckets < w_eff

    hint_file_ms, hint_fn_ms, hint_slow_node_ms = _load_ci_shard_weight_hints(root)
    fn_counts: dict[str, int] = {}
    if item_nodeids is not None:
        for idx_c, nid_c in enumerate(item_nodeids):
            fk = _base_fn_key(item_paths_rel[idx_c], nid_c)
            fn_counts[fk] = fn_counts.get(fk, 0) + 1

    subproc_names = frozenset({"subprocess", "Popen", "create_subprocess_exec", "create_subprocess_shell"})
    subproc_rel_set: set[str] = set()
    for rel_it in file_counts:
        if rel_it in durations or rel_it in hint_file_ms:
            continue
        fp = root / rel_it
        if not fp.is_file():
            continue
        try:
            raw_bytes = fp.read_bytes()
        except OSError:
            continue
        if b"subprocess" not in raw_bytes and b"Popen" not in raw_bytes:
            continue
        try:
            tree = ast.parse(raw_bytes)
        except Exception:
            continue
        found_sp = False
        for node in ast.walk(tree):
            if isinstance(node, ast.Import):
                if any(
                    alias.name == "subprocess" or alias.name.startswith("subprocess.")
                    for alias in node.names
                ):
                    found_sp = True
                    break
            elif isinstance(node, ast.ImportFrom):
                if (
                    node.module == "subprocess"
                    or (node.module or "").startswith("subprocess.")
                    or any(alias.name in subproc_names for alias in node.names)
                ):
                    found_sp = True
                    break
            elif isinstance(node, ast.Attribute) and node.attr in subproc_names:
                found_sp = True
                break
            elif isinstance(node, ast.Name) and node.id in subproc_names:
                found_sp = True
                break
        if found_sp:
            subproc_rel_set.add(rel_it)

    def _est_item_ms(idx_i: int) -> float:
        rel_it = item_paths_rel[idx_i]
        nid: str | None = None
        fn_key: str | None = None
        if item_nodeids is not None:
            nid = item_nodeids[idx_i]
            n_dur = durations.get(f"node::{nid}")
            if n_dur is not None and n_dur > 0.0:
                return n_dur
            fn_key = _base_fn_key(rel_it, nid)
            f_dur = durations.get(fn_key)
            if f_dur is not None and f_dur > 0.0:
                return f_dur
        if item_xgroups is not None:
            xg = item_xgroups[idx_i]
            if xg:
                x_dur = durations.get(f"xgroup::{xg}")
                if x_dur is not None and x_dur > 0.0:
                    return x_dur
        dur = durations.get(rel_it)
        if dur is not None and dur > 0.0:
            return dur / max(1, file_counts.get(rel_it, 1))
        if nid is not None:
            if hint_slow_node_ms:
                after_file = nid.split("::", 1)[1] if "::" in nid else ""
                norm_nid = f"{rel_it}::{after_file}" if after_file else nid
                hs_ms = hint_slow_node_ms.get(norm_nid)
                if hs_ms is not None and hs_ms > 0.0:
                    return hs_ms
            if hint_fn_ms and fn_key is not None:
                hf_ms = hint_fn_ms.get(fn_key)
                if hf_ms is not None and hf_ms > 0.0:
                    return hf_ms / max(1, fn_counts.get(fn_key, 1))
        h_ms = hint_file_ms.get(rel_it)
        if h_ms is not None and h_ms > 0.0:
            return h_ms / max(1, file_counts.get(rel_it, 1))
        if rel_it in subproc_rel_set:
            return max(120.0, 240.0 / math.sqrt(max(1, file_counts.get(rel_it, 1))))
        return (
            25.0
            if item_is_async[idx_i]
            else max(1.0, 20.0 / math.sqrt(max(1, file_counts.get(rel_it, 1))))
        )

    def _has_measured_duration(idx_i: int) -> bool:
        rel_it = item_paths_rel[idx_i]
        if item_nodeids is not None:
            nid = item_nodeids[idx_i]
            if (durations.get(f"node::{nid}") or 0.0) > 0.0:
                return True
            if (durations.get(_base_fn_key(rel_it, nid)) or 0.0) > 0.0:
                return True
        dur = durations.get(rel_it)
        return dur is not None and dur > 0.0

    def _split_stateless_bucket(idxs: list[int], coalesce_params: bool = False) -> list[list[int]]:
        if w_eff <= 1 or len(idxs) <= 1 or any(item_paths_rel[i] in locked_rel_set for i in idxs):
            return [list(idxs)]
        solo_chunks: list[list[int]] = []
        rem: list[int] = []
        has_hermetic_async_rem = False
        for i in idxs:
            est_i = _est_item_ms(i)
            if item_is_async[i]:
                if async_io_concurrency > 1 and item_paths_rel[i] in hermetic_async_set and est_i < 250.0:
                    rem.append(i)
                    has_hermetic_async_rem = True
                else:
                    solo_chunks.append([i])
            elif est_i >= 250.0:
                solo_chunks.append([i])
            else:
                rem.append(i)
        if not rem:
            return solo_chunks
        if len(rem) == 1:
            return solo_chunks + [rem]

        est_ms = sum(_est_item_ms(i) for i in rem)
        mean_ms = est_ms / len(rem)
        has_measured = any(_has_measured_duration(i) for i in rem)
        has_subproc_rem = any(item_paths_rel[i] in subproc_rel_set for i in rem)
        if has_hermetic_async_rem:
            # Keep 2-16 hermetic async coroutines per chunk so one worker event loop multiplexes them.
            csz = max(2, min(16, (len(rem) + w_eff - 1) // w_eff))
        elif not has_measured and has_subproc_rem:
            csz = max(1, min(4, (len(rem) + max(1, 2 * w_eff) - 1) // max(1, 2 * w_eff)))
        elif est_ms >= 150.0 and mean_ms >= 80.0:
            csz = 1
        elif not has_measured:
            unmeasured_cap = max(1, min(16, max(1, std_total // target_chunks)))
            if len(rem) <= 16:
                csz = 1
            elif len(rem) <= 32:
                csz = max(1, min(2, unmeasured_cap))
            elif len(rem) <= 128:
                csz = max(1, min(4, unmeasured_cap))
            else:
                csz = max(1, min(16, unmeasured_cap))
        elif est_ms >= 150.0:
            csz = max(1, min(4, len(rem) // max(2, w_eff)))
        elif len(rem) > dominant_thresh:
            csz = max(4, min(16, (len(rem) + target_chunks - 1) // target_chunks))
        else:
            csz = len(rem)
        if need_intra_bucket_split and not has_hermetic_async_rem:
            max_csz = max(1, len(rem) // w_eff)
            if csz > max_csz:
                csz = max_csz

        chunks: list[list[int]] = list(solo_chunks)
        if coalesce_params and item_nodeids is not None:
            by_pid: dict[str, list[int]] = {}
            untagged: list[int] = []
            for i in rem:
                pid = _extract_param_id(item_nodeids[i])
                if pid is not None:
                    by_pid.setdefault(pid, []).append(i)
                else:
                    untagged.append(i)
            if (
                1 < len(by_pid) < len(rem)
                and (not need_intra_bucket_split or len(by_pid) >= w_eff)
            ):
                pack_cap = max(1, csz) if need_intra_bucket_split else max(2, csz)
                cur: list[int] = []
                for grp in by_pid.values():
                    if len(grp) > pack_cap:
                        if cur:
                            chunks.append(cur)
                            cur = []
                        chunks.extend(grp[p : p + pack_cap] for p in range(0, len(grp), pack_cap))
                        continue
                    if cur and len(cur) + len(grp) > pack_cap:
                        chunks.append(cur)
                        cur = []
                    cur.extend(grp)
                if cur:
                    chunks.append(cur)
                if untagged:
                    chunks.extend(untagged[p : p + max(1, csz)] for p in range(0, len(untagged), max(1, csz)))
                return chunks
        chunks.extend(rem[p : p + max(1, csz)] for p in range(0, len(rem), max(1, csz)))
        return chunks

    indiv_front_thresh = max(16, std_total // max(1, 2 * w_eff))
    tagged_std: list[tuple[int, list[int]]] = []
    for idxs in stateful_buckets_list:
        prio_tier = 0 if (w_eff > 1 and len(idxs) >= indiv_front_thresh) else 1
        tagged_std.append((prio_tier, list(idxs)))
    for idxs in stateless_cls_list:
        for chunk in _split_stateless_bucket(idxs, coalesce_params=False):
            tagged_std.append((1, chunk))
    for f_idxs in free_by_file_list:
        for chunk in _split_stateless_bucket(f_idxs, coalesce_params=True):
            tagged_std.append((1, chunk))

    tagged_std.sort(key=lambda u: (u[0], -sum(_est_item_ms(i) for i in u[1]), -len(u[1])))
    std_units: list[tuple[str, list[int]]] = [("std", chunk) for _, chunk in tagged_std]
    units: list[tuple[str, Any]] = list(front_units or ()) + list(std_units)
    for _, idx, _ in sorted(sym_units, key=lambda x: -x[2]):
        units.append(("sym", idx))
    return units, dur_mtime_ns


def _load_unit_durations(root: Path) -> dict[str, float]:
    durs, _ = _load_unit_durations_with_mtime(root)
    return durs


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


_RYJIN_SWEEP_PREFIXES = (
    "ryjin_run_",
    "ryjin_sz_",
    "ryjin_cold_",
    "ryjin_spawn_",
    "ryjin_spool_",
)


def _sweep_dead_ryjin_tempdirs(min_age_sec: float = 5.0) -> int:
    """Remove stale PID-tagged ryjin temp directories whose owning process is dead."""
    if os.name != "posix":
        return 0
    removed = 0
    my_pid = os.getpid()
    parent_pid = os.getppid()
    now = time.time()
    tmp_root = tempfile.gettempdir()
    try:
        with os.scandir(tmp_root) as it:
            for entry in it:
                name = entry.name
                matched_prefix = None
                for pref in _RYJIN_SWEEP_PREFIXES:
                    if name.startswith(pref):
                        matched_prefix = pref
                        break
                if matched_prefix is None:
                    continue
                try:
                    if entry.is_symlink() or not entry.is_dir(follow_symlinks=False):
                        continue
                    rest = name[len(matched_prefix) :]
                    pid_str, sep, tail = rest.partition("_")
                    if not sep or not tail or not pid_str.isdigit() or len(pid_str) > 10:
                        continue
                    try:
                        pid = int(pid_str)
                    except ValueError:
                        continue
                    if pid <= 1 or pid == my_pid or pid == parent_pid:
                        continue
                    st = entry.stat(follow_symlinks=False)
                    if min_age_sec > 0.0 and (now - st.st_mtime) < min_age_sec:
                        continue
                    if _is_pid_alive(pid):
                        continue
                    shutil.rmtree(entry.path, ignore_errors=True)
                    removed += 1
                except OSError:
                    continue
    except OSError:
        pass
    return removed


class _WorkerActiveTracker:
    """Pre-opened per-worker status file recording the currently executing node_id."""

    __slots__ = ("_fh",)

    def __init__(self, path: str | None) -> None:
        self._fh: Any = None
        if path:
            try:
                self._fh = open(path, "w", encoding="utf-8")
            except OSError:
                self._fh = None

    def set_active(self, node_id: str) -> None:
        fh = self._fh
        if fh is None:
            return
        try:
            fh.seek(0)
            fh.write(f"{time.time():.3f}\t{node_id}\n")
            fh.truncate()
            fh.flush()
        except OSError:
            pass

    def clear(self) -> None:
        fh = self._fh
        if fh is None:
            return
        try:
            fh.seek(0)
            fh.truncate(0)
            fh.flush()
        except OSError:
            pass

    def close(self) -> None:
        fh = self._fh
        self._fh = None
        if fh is not None:
            try:
                fh.close()
            except OSError:
                pass


class _FlushingTestCaseList(list):
    """List subclass that streams completed test case dicts to a per-worker JSONL file."""

    def __init__(self, initial: list[dict[str, Any]], path: str | None) -> None:
        super().__init__()
        self._fh: Any = None
        if path:
            try:
                self._fh = open(path, "w", encoding="utf-8")
            except OSError:
                self._fh = None
        for item in initial:
            self.append(item)

    def _write_item(self, item: Any) -> None:
        fh = self._fh
        if fh is None:
            return
        try:
            fh.write(json.dumps(item, ensure_ascii=False) + "\n")
            fh.flush()
        except (OSError, TypeError, ValueError):
            pass

    def append(self, item: Any) -> None:
        super().append(item)
        self._write_item(item)

    def extend(self, items: Any) -> None:
        for item in items:
            self.append(item)

    def close(self) -> None:
        fh = self._fh
        self._fh = None
        if fh is not None:
            try:
                fh.close()
            except OSError:
                pass


def _read_partial_worker_test_cases(
    path: str | None,
) -> tuple[int, int, list[dict[str, Any]], list[dict[str, Any]]]:
    if not path:
        return (0, 0, [], [])
    passed = 0
    skipped = 0
    failures: list[dict[str, Any]] = []
    cases: list[dict[str, Any]] = []
    try:
        with open(path, "r", encoding="utf-8", errors="replace") as fh:
            for line in fh:
                line = line.strip()
                if not line:
                    continue
                try:
                    tc = json.loads(line)
                except json.JSONDecodeError:
                    continue
                if not isinstance(tc, dict):
                    continue
                cases.append(tc)
                st = str(tc.get("status") or "")
                if st == "passed":
                    passed += 1
                elif st in ("skipped", "xfailed"):
                    skipped += 1
                elif st in ("failed", "error"):
                    failures.append({
                        "node_id": str(tc.get("node_id") or ""),
                        "duration_ms": float(tc.get("duration_ms") or 0.0),
                        "stage": "call",
                        "exc_type": "AssertionError" if st == "failed" else "Error",
                        "hit_project_code": False,
                        "longrepr": str(tc.get("trace") or tc.get("message") or ""),
                        "locals": None,
                    })
    except OSError:
        pass
    return (passed, skipped, failures, cases)


def _read_active_worker_status(path: str | None, now: float | None = None) -> tuple[str | None, float | None]:
    if not path:
        return (None, None)
    try:
        with open(path, "r", encoding="utf-8", errors="replace") as fh:
            raw = fh.read(4096).strip()
    except OSError:
        return (None, None)
    if not raw or "\t" not in raw:
        return (None, None)
    ts_str, node_id = raw.split("\t", 1)
    node_id = node_id.strip()
    if not node_id:
        return (None, None)
    try:
        ts = float(ts_str)
        cur = time.time() if now is None else now
        elapsed = max(0.0, cur - ts)
    except ValueError:
        elapsed = None
    return (node_id, elapsed)


def _format_active_workers_lines(entries: list[tuple[int, str | None, float | None]]) -> list[str]:
    lines: list[str] = []
    for wid, node_id, elapsed_s in entries:
        if node_id:
            if elapsed_s is not None:
                lines.append(f"  worker {wid}: {node_id} (in-flight {elapsed_s:.2f}s)")
            else:
                lines.append(f"  worker {wid}: {node_id}")
        else:
            lines.append(f"  worker {wid}: worker-{wid} (idle)")
    return lines


def _write_stderr_direct(msg: str) -> None:
    if not msg:
        return
    if not msg.endswith("\n"):
        msg += "\n"
    data = msg.encode("utf-8", "replace")
    diag_fd = globals().get("_HOST_DIAG_FD", -1)
    if diag_fd >= 0 and os.getpid() == _HOST_CTX.owner_pid:
        try:
            os.write(diag_fd, data)
            return
        except OSError:
            pass
    try:
        os.write(2, data)
        return
    except OSError:
        pass
    try:
        err = sys.__stderr__ if sys.__stderr__ is not None else sys.stderr
        if err is not None:
            err.write(msg)
            err.flush()
    except Exception:
        pass


class _HostRuntimeContext:
    def __init__(self) -> None:
        self.owner_pid: int = os.getpid()
        self.cold_run_dir: str | None = None
        self.lifeline_fd: int = -1
        self.sz_mgr: Any = None
        self.daemon_cleanup_fn: Any = None
        self.active_status_paths: dict[int, str] = {}
        self.active_worker_pids: dict[int, int] = {}
        self.active_worker_procs: dict[int, Any] = {}
        self.active_worker_threads: dict[int, Any] = {}
        self.active_tmp_dirs: set[str] = set()
        self.in_cleanup: bool = False

    def reset_in_child(self) -> None:
        lfd = self.lifeline_fd
        self.lifeline_fd = -1
        if lfd >= 0:
            try:
                os.close(lfd)
            except OSError:
                pass
        self.owner_pid = os.getpid()
        self.cold_run_dir = None
        self.sz_mgr = None
        self.daemon_cleanup_fn = None
        self.active_status_paths.clear()
        self.active_worker_pids.clear()
        self.active_worker_procs.clear()
        self.active_worker_threads.clear()
        self.active_tmp_dirs.clear()
        self.in_cleanup = False

    def collect_active_entries(self) -> list[tuple[int, str | None, float | None]]:
        if not self.active_status_paths:
            return []
        now = time.time()
        if self.active_worker_pids:
            wids = sorted(self.active_worker_pids.keys())
        elif self.active_worker_procs:
            wids = sorted(w for w, p in self.active_worker_procs.items() if p.poll() is None)
        elif self.active_worker_threads:
            wids = sorted(w for w, t in self.active_worker_threads.items() if t.is_alive())
        else:
            wids = sorted(self.active_status_paths.keys())
        out: list[tuple[int, str | None, float | None]] = []
        for w in wids:
            p = self.active_status_paths.get(w)
            nid, elapsed = _read_active_worker_status(p, now)
            out.append((w, nid, elapsed))
        return out


_HOST_CTX = _HostRuntimeContext()
_HAS_RUST_SUPERVISOR = os.environ.pop("RYJIN_RUST_SUPERVISOR", None) == "1"
_USE_COLD_LIFELINE = os.environ.pop("RYJIN_COLD_LIFELINE", None) == "1"
_HOST_DIAG_FD = -1
if _USE_COLD_LIFELINE and os.name == "posix":
    try:
        _HOST_DIAG_FD = os.dup(2)
        os.set_inheritable(_HOST_DIAG_FD, False)
    except OSError:
        _HOST_DIAG_FD = -1


def _redirect_worker_stderr(stderr_file: str) -> None:
    global _HOST_DIAG_FD
    if os.name != "posix":
        return
    if _HOST_DIAG_FD >= 0:
        try:
            os.close(_HOST_DIAG_FD)
        except OSError:
            pass
        _HOST_DIAG_FD = -1
    try:
        fd = os.open(stderr_file, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    except OSError:
        try:
            fd = os.open(os.devnull, os.O_WRONLY)
        except OSError:
            return
    try:
        os.dup2(fd, 2)
    except OSError:
        pass
    finally:
        if fd > 2:
            try:
                os.close(fd)
            except OSError:
                pass


def _restore_child_signal_handlers() -> None:
    _HOST_CTX.reset_in_child()
    try:
        signal.signal(signal.SIGINT, signal.default_int_handler)
    except (OSError, ValueError):
        pass
    for _sn in ("SIGTERM", "SIGHUP"):
        _s = getattr(signal, _sn, None)
        if _s is not None:
            try:
                signal.signal(_s, signal.SIG_DFL)
            except (OSError, ValueError):
                pass


def _check_lifeline_eof() -> bool:
    lfd = _HOST_CTX.lifeline_fd
    if lfd < 0 or os.name != "posix":
        return False
    try:
        r, _, _ = select.select([lfd], [], [], 0.0)
        if not r:
            return False
        data = os.read(lfd, 64)
        return len(data) == 0
    except InterruptedError:
        return False
    except (OSError, ValueError):
        return True


def _wait_poll_slice(dt: float) -> None:
    lfd = _HOST_CTX.lifeline_fd
    if lfd >= 0 and os.name == "posix":
        try:
            select.select([lfd], [], [], dt)
            return
        except (InterruptedError, OSError, ValueError):
            return
    time.sleep(dt)


def _terminate_and_cleanup_host(signum: int, reason: str, exit_code: int | None = None) -> None:
    if _HOST_CTX.in_cleanup or os.getpid() != _HOST_CTX.owner_pid:
        return
    _HOST_CTX.in_cleanup = True
    entries = _HOST_CTX.collect_active_entries()
    if entries:
        lines = _format_active_workers_lines(entries)
        _write_stderr_direct(f"ryjin: interrupted by {reason}; active in-flight tests:\n" + "\n".join(lines))
    for pid in list(_HOST_CTX.active_worker_pids.values()):
        try:
            os.kill(pid, signal.SIGKILL)
        except OSError:
            pass
    for pid in list(_HOST_CTX.active_worker_pids.values()):
        try:
            os.waitpid(pid, 0)
        except OSError:
            pass
    _HOST_CTX.active_worker_pids.clear()
    for proc in list(_HOST_CTX.active_worker_procs.values()):
        if proc.poll() is None:
            try:
                proc.kill()
            except OSError:
                pass
    for proc in list(_HOST_CTX.active_worker_procs.values()):
        try:
            proc.wait(timeout=1.0)
        except Exception:
            pass
    _HOST_CTX.active_worker_procs.clear()
    mgr = _HOST_CTX.sz_mgr
    _HOST_CTX.sz_mgr = None
    if mgr is not None:
        try:
            if hasattr(mgr, "close_for_signal"):
                mgr.close_for_signal()
            else:
                mgr.close()
        except Exception:
            pass
    _cleanup_cov_pth_files()
    for tdir in list(_HOST_CTX.active_tmp_dirs):
        try:
            if os.path.isdir(tdir):
                shutil.rmtree(tdir, ignore_errors=True)
        except OSError:
            pass
    _HOST_CTX.active_tmp_dirs.clear()
    d_clean = _HOST_CTX.daemon_cleanup_fn
    _HOST_CTX.daemon_cleanup_fn = None
    if callable(d_clean):
        try:
            d_clean()
        except Exception:
            pass
    cdir = _HOST_CTX.cold_run_dir
    _HOST_CTX.cold_run_dir = None
    if cdir and os.path.isdir(cdir):
        try:
            shutil.rmtree(cdir, ignore_errors=True)
        except OSError:
            pass
    code = (128 + int(signum)) if exit_code is None else int(exit_code)
    os._exit(code)


def _install_host_signal_handlers(daemon_idle_exit_zero: bool = False) -> None:
    if os.name != "posix":
        return

    def _on_signal(signum: int, _frame: Any) -> None:
        try:
            sig_name = signal.Signals(signum).name
        except Exception:
            sig_name = f"signal {signum}"
        has_active = bool(
            _HOST_CTX.active_status_paths
            or _HOST_CTX.active_worker_pids
            or _HOST_CTX.active_worker_procs
            or _HOST_CTX.active_worker_threads
        )
        code = 0 if (daemon_idle_exit_zero and not has_active) else (128 + int(signum))
        _terminate_and_cleanup_host(signum, sig_name, exit_code=code)

    for _sn in ("SIGTERM", "SIGINT", "SIGHUP"):
        _s = getattr(signal, _sn, None)
        if _s is not None:
            try:
                signal.signal(_s, _on_signal)
            except (OSError, ValueError):
                pass


def _read_cold_request_json() -> dict[str, Any]:
    buf = bytearray()
    while True:
        chunk = os.read(0, 65536)
        if not chunk:
            break
        nl = chunk.find(b"\n")
        if nl != -1:
            buf.extend(chunk[:nl])
            break
        buf.extend(chunk)
    return json.loads(buf.decode("utf-8"))


def _build_timeout_failure_and_case(
    wid: int,
    active_node_id: str | None,
    elapsed_s: float | None,
    timeout_sec: float,
    root_real: str,
    emit_test_cases: bool,
) -> tuple[dict[str, Any], dict[str, Any] | None]:
    node_id = active_node_id or f"worker-{wid}"
    elapsed_note = f" (in-flight {elapsed_s:.2f}s)" if elapsed_s is not None else ""
    duration_ms = round((elapsed_s if elapsed_s is not None else timeout_sec) * 1000.0, 2)
    longrepr = (
        f"Execution exceeded hard wall-clock timeout ({timeout_sec:.2f}s); "
        f"worker {wid} hung on {node_id}{elapsed_note} and was terminated."
    )
    fail_entry: dict[str, Any] = {
        "node_id": node_id,
        "duration_ms": duration_ms,
        "stage": "call",
        "exc_type": "TimeoutError",
        "hit_project_code": False,
        "longrepr": longrepr,
        "locals": None,
    }
    tc_entry: dict[str, Any] | None = None
    if emit_test_cases:
        if "::" in node_id:
            file_rel, classname, name = _split_nodeid_for_junit(node_id, "", root_real)
        else:
            file_rel, classname, name = "", "", node_id
        tc_entry = {
            "node_id": node_id,
            "file": file_rel,
            "classname": classname,
            "name": name,
            "status": "failed",
            "duration_ms": duration_ms,
            "retries": 0,
            "flaky": False,
            "message": f"TimeoutError: worker {wid} hung on {node_id}{elapsed_note}",
            "trace": longrepr,
            "stdout": None,
            "stderr": None,
            "rerun_traces": [],
        }
    return (fail_entry, tc_entry)


def _make_timeout_response(
    backend_label: str,
    actual_workers: int,
    timeout_sec: float,
    collect_ms: float,
    t_exec0: float,
    sym_cases: int,
    direct_cases: int,
    force_daemon_exit: bool = False,
    unfinished_workers: list[tuple[int, str | None, float | None]] | None = None,
    root_real: str = "",
    emit_test_cases: bool = False,
    partial_passed: int = 0,
    partial_skipped: int = 0,
    partial_failures: list[dict[str, Any]] | None = None,
    partial_test_cases: list[dict[str, Any]] | None = None,
    partial_reruns: int = 0,
    partial_flaky: int = 0,
) -> dict[str, Any]:
    failures: list[dict[str, Any]] = list(partial_failures or ())
    test_cases: list[dict[str, Any]] = list(partial_test_cases or ()) if emit_test_cases else []
    if unfinished_workers:
        for wid, active_nid, elapsed_s in unfinished_workers:
            fe, tc = _build_timeout_failure_and_case(
                wid=wid,
                active_node_id=active_nid,
                elapsed_s=elapsed_s,
                timeout_sec=timeout_sec,
                root_real=root_real,
                emit_test_cases=emit_test_cases,
            )
            failures.append(fe)
            if tc is not None:
                test_cases.append(tc)
        timeout_stderr = (
            f"ryjin: execution exceeded hard wall-clock timeout ({timeout_sec:.2f}s); "
            "terminated hung workers:\n"
            + "\n".join(_format_active_workers_lines(unfinished_workers))
        )
    else:
        failures.append({
            "node_id": "<timeout>",
            "duration_ms": round(timeout_sec * 1000.0, 2),
            "stage": "call",
            "exc_type": "TimeoutError",
            "hit_project_code": False,
            "longrepr": f"Execution exceeded hard wall-clock timeout ({timeout_sec:.2f}s); hung workers were terminated.",
            "locals": None,
        })
        timeout_stderr = (
            f"ryjin: execution exceeded hard wall-clock timeout ({timeout_sec:.2f}s); "
            "hung workers were terminated."
        )
    if not _HAS_RUST_SUPERVISOR:
        _write_stderr_direct(timeout_stderr)
    res: dict[str, Any] = {
        "ok": True,
        "timed_out": True,
        "timeout_stderr": timeout_stderr,
        "backend_used": backend_label,
        "workers_used": actual_workers,
        "passed": int(partial_passed),
        "failed": len(failures),
        "skipped": int(partial_skipped),
        "failures": failures,
        "probes": [],
        "cov_files_hit": 0,
        "cov_lines_hit": 0,
        "cov_file_lines": {},
        "branch_arcs": {},
        "dyn_reach": {},
        "file_durations_ms": {},
        "reruns": int(partial_reruns),
        "flaky": int(partial_flaky),
        "test_cases": test_cases,
        "collect_ms": collect_ms,
        "exec_ms": round((time.perf_counter() - t_exec0) * 1000.0, 2),
        "sym_cases": sym_cases,
        "direct_cases": direct_cases,
        "maxfail_reached": False,
        "cleared_lastfailed": [],
    }
    if force_daemon_exit:
        res["_force_daemon_exit"] = True
    return res


_CONFIG_FILES = ("pytest.toml", ".pytest.toml", "pytest.ini", ".pytest.ini", "pyproject.toml", "tox.ini", "setup.cfg")
_ENV_NAME_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*$")
_DOTENV_VAR_RE = re.compile(r"\$\{([A-Za-z_][A-Za-z0-9_]*)\}|\$([A-Za-z_][A-Za-z0-9_]*)")
_PYTEST_ENV_VAR_RE = re.compile(r"\{([A-Za-z_][A-Za-z0-9_]*)\}")


def _parse_ini_bool(raw: Any) -> bool:
    if isinstance(raw, bool):
        return raw
    if isinstance(raw, (int, float)):
        return bool(raw)
    return str(raw).strip().lower() in ("1", "true", "yes", "on")


def _split_ini_linelist(raw: Any) -> list[str]:
    if raw is None:
        return []
    if isinstance(raw, (list, tuple)):
        items = [str(x).strip() for x in raw]
    else:
        items = [line.strip() for line in str(raw).splitlines()]
    return [line for line in items if line and not line.startswith("#") and not line.startswith(";")]


def _pytest_major_version() -> int:
    try:
        import pytest
        return int(str(pytest.__version__).split(".", 1)[0])
    except Exception:
        return 9


def _extract_pytest_env_toml_lines(tbl: dict[str, Any]) -> list[Any]:
    """Convert `[tool.pytest_env]` / `[pytest_env]` TOML entries into structured overlay specs.
    Unlike INI `env`, TOML disables `{VAR}` expansion unless `transform = true`."""
    out: list[Any] = []
    for raw_key, raw_spec in tbl.items():
        key = str(raw_key).strip()
        if not key:
            continue
        if isinstance(raw_spec, dict):
            if _parse_ini_bool(raw_spec.get("unset", False)):
                out.append((key, None, False, False))
                continue
            if "value" not in raw_spec:
                continue
            skip_if_set = _parse_ini_bool(raw_spec.get("skip_if_set", False))
            transform = _parse_ini_bool(raw_spec.get("transform", False))
            val = "" if raw_spec["value"] is None else str(raw_spec["value"])
            out.append((key, val, skip_if_set, transform))
        else:
            val = "" if raw_spec is None else str(raw_spec)
            out.append((key, val, False, False))
    return out


def _parse_env_config(
    root: Path,
    override_ini: list[str] | None = None,
    config_file: str | None = None,
) -> tuple[list[str], list[Any], bool]:
    """Parse `env_files`, `env`, `env_override_existing_values`, and `[tool.pytest_env]`."""
    env_files: list[str] = []
    env_lines: list[Any] = []
    toml_env_lines: list[Any] = []
    override_existing = False
    allow_pytest_toml = _pytest_major_version() >= 9

    candidates: list[tuple[str, Path]] = []
    if config_file:
        cfp = Path(config_file)
        if not cfp.is_absolute():
            cfp = root / cfp
        candidates.append((cfp.name, cfp))
    else:
        for cfg_name in _CONFIG_FILES:
            if not allow_pytest_toml and cfg_name in ("pytest.toml", ".pytest.toml"):
                continue
            candidates.append((cfg_name, root / cfg_name))

    for cfg_name, cp_path in candidates:
        if not cp_path.is_file():
            continue
        if cfg_name in ("pytest.toml", ".pytest.toml") or (
            config_file and cfg_name != "pyproject.toml" and cp_path.suffix == ".toml"
        ):
            try:
                import tomllib
                data = tomllib.loads(cp_path.read_text(encoding="utf-8", errors="ignore"))
            except Exception:
                break
            pytest_tbl = data.get("pytest") if allow_pytest_toml else None
            if not isinstance(pytest_tbl, dict) and config_file and cfg_name not in ("pytest.toml", ".pytest.toml"):
                raw_tp = data.get("tool", {}).get("pytest")
                if isinstance(raw_tp, dict):
                    ini_sub = raw_tp.get("ini_options")
                    pytest_tbl = ini_sub if isinstance(ini_sub, dict) else (raw_tp if allow_pytest_toml else None)
            if isinstance(pytest_tbl, dict):
                if "env_files" in pytest_tbl:
                    env_files = _split_ini_linelist(pytest_tbl.get("env_files"))
                if "env" in pytest_tbl:
                    env_lines = _split_ini_linelist(pytest_tbl.get("env"))
                if "env_override_existing_values" in pytest_tbl:
                    override_existing = _parse_ini_bool(pytest_tbl.get("env_override_existing_values"))
            raw_ptenv = data.get("pytest_env")
            if isinstance(raw_ptenv, dict):
                toml_env_lines = _extract_pytest_env_toml_lines(raw_ptenv)
            else:
                raw_tool_ptenv = data.get("tool", {}).get("pytest_env")
                if isinstance(raw_tool_ptenv, dict):
                    toml_env_lines = _extract_pytest_env_toml_lines(raw_tool_ptenv)
            break
        if cfg_name == "pyproject.toml":
            try:
                import tomllib
                data = tomllib.loads(cp_path.read_text(encoding="utf-8", errors="ignore"))
            except Exception:
                continue
            tool_tbl = data.get("tool", {})
            raw_tool_ptenv = tool_tbl.get("pytest_env") if isinstance(tool_tbl, dict) else None
            if isinstance(raw_tool_ptenv, dict):
                toml_env_lines = _extract_pytest_env_toml_lines(raw_tool_ptenv)
            pytest_tbl = tool_tbl.get("pytest", {}) if isinstance(tool_tbl, dict) else {}
            if not isinstance(pytest_tbl, dict):
                if toml_env_lines:
                    break
                continue
            ini_opts = pytest_tbl.get("ini_options")
            has_ini_opts = isinstance(ini_opts, dict)
            if not has_ini_opts and (not allow_pytest_toml or not pytest_tbl):
                if toml_env_lines:
                    break
                continue
            tbl = ini_opts if has_ini_opts else pytest_tbl
            if "env_files" in tbl:
                env_files = _split_ini_linelist(tbl.get("env_files"))
            if "env" in tbl:
                env_lines = _split_ini_linelist(tbl.get("env"))
            if "env_override_existing_values" in tbl:
                override_existing = _parse_ini_bool(tbl.get("env_override_existing_values"))
            break
        section = "tool:pytest" if cfg_name == "setup.cfg" else "pytest"
        parser = configparser.ConfigParser(interpolation=None, strict=False)
        try:
            parser.read(cp_path, encoding="utf-8")
        except Exception:
            if cfg_name in ("pytest.ini", ".pytest.ini"):
                break
            continue
        if not parser.has_section(section):
            if cfg_name in ("pytest.ini", ".pytest.ini"):
                break
            continue
        raw_files = parser.get(section, "env_files", fallback=None)
        if raw_files is not None:
            env_files = _split_ini_linelist(raw_files)
        raw_env = parser.get(section, "env", fallback=None)
        if raw_env is not None:
            env_lines = _split_ini_linelist(raw_env)
        raw_ov = parser.get(section, "env_override_existing_values", fallback=None)
        if raw_ov is not None:
            override_existing = _parse_ini_bool(raw_ov)
        break

    if not toml_env_lines and not config_file:
        for tname, tpath in (("pyproject.toml", root / "pyproject.toml"), ("pytest.toml", root / "pytest.toml"), (".pytest.toml", root / ".pytest.toml")):
            if not tpath.is_file():
                continue
            try:
                import tomllib
                tdata = tomllib.loads(tpath.read_text(encoding="utf-8", errors="ignore"))
            except Exception:
                continue
            raw_tbl = tdata.get("tool", {}).get("pytest_env") if tname == "pyproject.toml" else tdata.get("pytest_env")
            if isinstance(raw_tbl, dict):
                toml_env_lines = _extract_pytest_env_toml_lines(raw_tbl)
                break

    ov_env_files: list[str] = []
    ov_env_lines: list[Any] = []
    saw_ov_files = False
    saw_ov_env = False
    for raw_entry in (override_ini or ()):
        if "=" not in raw_entry:
            continue
        key, val = raw_entry.split("=", 1)
        key = key.strip()
        if key == "env_files":
            saw_ov_files = True
            ov_env_files.extend(_split_ini_linelist(val))
        elif key == "env":
            saw_ov_env = True
            ov_env_lines.extend(_split_ini_linelist(val))
        elif key == "env_override_existing_values":
            override_existing = _parse_ini_bool(val)
    if saw_ov_files:
        env_files = ov_env_files
    if saw_ov_env:
        env_lines = ov_env_lines
    elif toml_env_lines:
        env_lines = [*env_lines, *toml_env_lines]
    return env_files, env_lines, override_existing


def _expand_dotenv_vars(text: str, live_env: dict[str, str]) -> str:
    return _DOTENV_VAR_RE.sub(lambda m: live_env.get(m.group(1) or m.group(2), ""), text)


def _parse_dotenv_value(raw_val: str, live_env: dict[str, str]) -> str:
    val = raw_val.lstrip()
    if not val:
        return ""
    if val[0] == "'":
        end = val.find("'", 1)
        return val[1:end] if end != -1 else val[1:]
    if val[0] == '"':
        out: list[str] = []
        i = 1
        n = len(val)
        while i < n:
            ch = val[i]
            if ch == "\\" and i + 1 < n:
                nxt = val[i + 1]
                if nxt == "n":
                    out.append("\n")
                elif nxt == "r":
                    out.append("\r")
                elif nxt == "t":
                    out.append("\t")
                elif nxt == '"':
                    out.append('"')
                elif nxt == "\\":
                    out.append("\\")
                elif nxt == "$":
                    out.append("$")
                else:
                    out.append("\\")
                    out.append(nxt)
                i += 2
                continue
            if ch == '"':
                break
            if ch == "$":
                m = _DOTENV_VAR_RE.match(val, i)
                if m is not None:
                    out.append(live_env.get(m.group(1) or m.group(2), ""))
                    i = m.end()
                    continue
            out.append(ch)
            i += 1
        return "".join(out)
    # Unquoted: stop at `#` at start or preceded by horizontal whitespace.
    end_idx = len(val)
    for idx, ch in enumerate(val):
        if ch == "#" and (idx == 0 or val[idx - 1] in (" ", "\t")):
            end_idx = idx
            break
    return _expand_dotenv_vars(val[:end_idx].rstrip(), live_env)


def _apply_dotenv_file(
    path: Path,
    live_env: dict[str, str],
    overlay: dict[str, str],
    override_existing: bool,
) -> None:
    if not path.is_file():
        return
    try:
        text = path.read_text(encoding="utf-8", errors="ignore")
    except OSError:
        return
    for raw_line in text.splitlines():
        line = raw_line.strip()
        if not line or line.startswith("#"):
            continue
        if line.startswith("export") and len(line) > 6 and line[6].isspace():
            line = line[6:].lstrip()
        if "=" not in line:
            continue
        raw_key, raw_val = line.split("=", 1)
        key = raw_key.strip()
        if not _ENV_NAME_RE.match(key):
            continue
        parsed_val = _parse_dotenv_value(raw_val, live_env)
        if not override_existing and key in live_env:
            continue
        live_env[key] = parsed_val
        overlay[key] = parsed_val


def _apply_pytest_env_lines(
    env_lines: list[Any],
    live_env: dict[str, str],
    overlay: dict[str, str | None],
) -> None:
    for entry in env_lines:
        if isinstance(entry, tuple):
            key, val_opt, skip_if_set, transform = entry
            if not key:
                continue
            if val_opt is None:
                live_env.pop(key, None)
                overlay[key] = None
                continue
            if skip_if_set and key in live_env:
                continue
            val = (
                _PYTEST_ENV_VAR_RE.sub(lambda m: live_env.get(m.group(1), m.group(0)), val_opt)
                if transform
                else val_opt
            )
            live_env[key] = val
            overlay[key] = val
            continue
        raw_entry = str(entry)
        is_unset_only = raw_entry.lstrip().startswith("U:") and "=" not in raw_entry
        if is_unset_only:
            key = raw_entry.lstrip()[2:].strip()
            if key:
                live_env.pop(key, None)
                overlay[key] = None
            continue
        if "=" not in raw_entry:
            continue
        raw_key, raw_val = raw_entry.split("=", 1)
        key = raw_key.strip()
        is_default = False
        is_raw = False
        is_unset = False
        while True:
            if key.startswith("D:"):
                is_default = True
                key = key[2:]
            elif key.startswith("R:"):
                is_raw = True
                key = key[2:]
            elif key.startswith("U:"):
                is_unset = True
                key = key[2:]
            else:
                break
        key = key.strip()
        if not key:
            continue
        if is_unset:
            live_env.pop(key, None)
            overlay[key] = None
            continue
        if is_default and key in live_env:
            continue
        val = raw_val.strip()
        if not is_raw:
            val = _PYTEST_ENV_VAR_RE.sub(lambda m: live_env.get(m.group(1), m.group(0)), val)
        live_env[key] = val
        overlay[key] = val


class _EnvOverlayManager:
    """Applies `pytest-dotenv` and `pytest-env` overlays with warm-daemon baseline restore."""

    def __init__(self) -> None:
        self.baseline: dict[str, str | None] = {}
        self.last_overlay: dict[str, str | None] = {}

    def seed_baseline(self, baseline: dict[str, str | None], last_overlay: dict[str, str | None] | None = None) -> None:
        self.baseline = dict(baseline)
        if last_overlay is not None:
            self.last_overlay = dict(last_overlay)

    def restore_to_baseline(self) -> None:
        for key, orig_val in list(self.baseline.items()):
            if orig_val is None:
                os.environ.pop(key, None)
            else:
                os.environ[key] = orig_val
        self.baseline.clear()
        self.last_overlay.clear()

    def apply_for_root(
        self,
        root: Path,
        override_ini: list[str] | None = None,
        config_file: str | None = None,
    ) -> tuple[bool, dict[str, str | None]]:
        env_files, env_lines, override_existing = _parse_env_config(
            root, override_ini, config_file=config_file
        )
        base_env = dict(os.environ)
        for key, orig_val in self.baseline.items():
            if orig_val is None:
                base_env.pop(key, None)
            else:
                base_env[key] = orig_val

        live_env = dict(base_env)
        new_overlay: dict[str, str | None] = {}
        for rel_or_abs in env_files:
            ep = Path(rel_or_abs)
            if not ep.is_absolute():
                ep = root / ep
            _apply_dotenv_file(ep, live_env, new_overlay, override_existing)
        _apply_pytest_env_lines(env_lines, live_env, new_overlay)

        overlay_changed = new_overlay != self.last_overlay
        touched_keys = set(self.last_overlay.keys()) | set(new_overlay.keys())
        for key in touched_keys:
            if key not in self.baseline:
                self.baseline[key] = os.environ.get(key)
        for key in list(self.last_overlay.keys()):
            if key not in new_overlay:
                orig_val = self.baseline.pop(key, None)
                if orig_val is None:
                    os.environ.pop(key, None)
                else:
                    os.environ[key] = orig_val
        for key, val in new_overlay.items():
            if val is None:
                os.environ.pop(key, None)
            else:
                os.environ[key] = val

        self.last_overlay = dict(new_overlay)
        return overlay_changed, new_overlay


_ENV_OVERLAY_MGR = _EnvOverlayManager()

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
        _ryjin_internal_token = _INTERNAL_PLUGIN_TOKEN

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
        syrupy_loaded: bool = False,
        inline_snapshot_loaded: bool = False,
        benchmark_loaded: bool = False,
        split_loaded: bool = False,
        randomly_loaded: bool = False,
        timeout_loaded: bool = False,
        numprocesses_default: int | None = None,
        inline_snapshot_default: str | None = None,
    ) -> None:
        self.ryjin_benchmark_disable = benchmark_disable
        self.ryjin_benchmark_skip = benchmark_skip
        self.ryjin_benchmark_only = benchmark_only
        self.ryjin_syrupy_loaded = syrupy_loaded
        self.ryjin_inline_snapshot_loaded = inline_snapshot_loaded
        self.ryjin_benchmark_loaded = benchmark_loaded
        self.ryjin_split_loaded = split_loaded
        self.ryjin_randomly_loaded = randomly_loaded
        self.ryjin_timeout_loaded = timeout_loaded
        self.ryjin_numprocesses_default = numprocesses_default
        self.ryjin_inline_snapshot_default = inline_snapshot_default

    def pytest_addoption(self, parser: Any) -> None:
        grp = parser.getgroup("ryjin_consolidated_plugins")
        specs: list[tuple[tuple[str, ...], dict[str, Any]]] = [
            (("--cov",), {"action": "append", "default": [], "nargs": "?", "const": True, "dest": "ryjin_cov_source"}),
            (("--cov-report",), {"action": "append", "default": [], "dest": "ryjin_cov_report"}),
            (("--cov-config",), {"action": "store", "default": None, "dest": "ryjin_cov_config"}),
            (("--cov-branch",), {"action": "store_true", "default": False, "dest": "ryjin_cov_branch"}),
            (("--cov-fail-under",), {"action": "store", "default": None, "dest": "ryjin_cov_fail_under"}),
            (("--no-cov",), {"action": "store_true", "default": False, "dest": "ryjin_no_cov"}),
            (("--no-cov-on-fail",), {"action": "store_true", "default": False, "dest": "ryjin_no_cov_on_fail"}),
            (("--cov-append",), {"action": "store_true", "default": False, "dest": "ryjin_cov_append"}),
            (("--cov-context",), {"action": "store", "default": None, "dest": "ryjin_cov_context"}),
            (("-n", "--numprocesses"), {"action": "store", "default": self.ryjin_numprocesses_default, "dest": "numprocesses"}),
            (("--dist",), {"action": "store", "default": None, "dest": "ryjin_dist"}),
            (("--maxprocesses",), {"action": "store", "default": None, "dest": "ryjin_maxprocesses"}),
            (("--junitxml",), {"action": "store", "default": None, "dest": "ryjin_junitxml"}),
            (("--junit-xml",), {"action": "store", "default": None, "dest": "ryjin_junitxml"}),
            (("--reruns",), {"action": "store", "type": int, "default": 0, "dest": "ryjin_reruns"}),
            (("--reruns-delay",), {"action": "store", "type": float, "default": 0.0, "dest": "ryjin_reruns_delay"}),
            (("--only-rerun",), {"action": "append", "default": [], "dest": "ryjin_only_rerun"}),
        ]
        if not self.ryjin_timeout_loaded:
            specs.extend([
                (("--timeout",), {"action": "store", "default": None, "dest": "timeout"}),
                (("--timeout-method",), {"action": "store", "default": None, "dest": "timeout_method"}),
                (("--timeout-func-only",), {"action": "store_true", "default": None, "dest": "timeout_func_only"}),
            ])
        if not self.ryjin_split_loaded:
            specs.extend([
                (("--splits",), {"action": "store", "default": None, "dest": "ryjin_splits"}),
                (("--group",), {"action": "store", "default": None, "dest": "ryjin_group"}),
            ])
        if not self.ryjin_randomly_loaded:
            specs.extend([
                (("--randomly-seed",), {"action": "store", "default": None, "dest": "ryjin_randomly_seed"}),
                (("--randomly-dont-reset-seed",), {"action": "store_true", "default": False}),
                (("--randomly-dont-reorganize",), {"action": "store_true", "default": False}),
            ])
        if not self.ryjin_benchmark_loaded:
            specs.extend([
                (("--benchmark-columns",), {"action": "store", "default": None}),
                (("--benchmark-group-by",), {"action": "store", "default": None}),
                (("--benchmark-warmup",), {"action": "store", "nargs": "?"}),
                (("--benchmark-disable",), {"action": "store_true", "default": False}),
                (("--benchmark-only",), {"action": "store_true", "default": False}),
                (("--benchmark-skip",), {"action": "store_true", "default": False}),
            ])
        if not self.ryjin_syrupy_loaded:
            specs.extend([
                (("--snapshot-update",), {"action": "store_true", "default": False, "dest": "ryjin_snapshot_update"}),
                (("--snapshot-warn-unused",), {"action": "store_true", "default": False, "dest": "ryjin_snapshot_warn_unused"}),
                (("--snapshot-details",), {"action": "store_true", "default": False, "dest": "ryjin_snapshot_details"}),
            ])
        if not self.ryjin_inline_snapshot_loaded:
            specs.append(
                (("--inline-snapshot",), {"action": "store", "default": self.ryjin_inline_snapshot_default, "dest": "inline_snapshot"})
            )
        for names, kw in specs:
            clean_kw = {k.strip(): v for k, v in kw.items()}
            if "-n" in names:
                try:
                    grp._addoption(*names, **clean_kw)
                    continue
                except Exception:
                    try:
                        grp.addoption("--numprocesses", **clean_kw)
                    except (ValueError, argparse.ArgumentError):
                        pass
                    continue
            try:
                grp.addoption(*names, **clean_kw)
            except (ValueError, argparse.ArgumentError):
                pass

        ini_specs: list[tuple[str, str, str, Any]] = [
            ("env", "environment variables to set (consolidated pytest-env)", "linelist", []),
            ("env_files", "dotenv files to load (consolidated pytest-dotenv)", "linelist", []),
            ("env_override_existing_values", "override existing environment variables from dotenv files", "bool", False),
            ("junit_family", "emit XML for schema: xunit1, xunit2, or legacy", "string", "xunit2"),
            ("junit_suite_name", "test suite name for JUnit XML output", "string", "pytest"),
            ("junit_logging", "write captured log messages to JUnit report", "string", "no"),
            ("junit_log_passing_tests", "write captured output for passing tests in JUnit report", "bool", True),
            ("junit_duration_report", "duration reporting mode for JUnit report", "string", "total"),
            ("junit_xunit1", "deprecated JUnit XML compatibility option", "bool", False),
        ]
        if not self.ryjin_timeout_loaded:
            ini_specs.extend([
                ("timeout", "per-test execution timeout in seconds (consolidated pytest-timeout)", "string", None),
                ("timeout_method", "timeout mechanism: signal or thread (consolidated pytest-timeout)", "string", None),
                ("timeout_func_only", "apply timeout only to test call phase (consolidated pytest-timeout)", "bool", False),
            ])
        for ini_name, ini_help, ini_type, ini_default in ini_specs:
            try:
                parser.addini(ini_name, ini_help, type=ini_type, default=ini_default)
            except ValueError:
                pass

    def pytest_configure(self, config: Any) -> None:
        if getattr(config.option, "numprocesses", None) is None and self.ryjin_numprocesses_default is not None:
            config.option.numprocesses = self.ryjin_numprocesses_default
        config.option.ryjin_numprocesses = getattr(config.option, "numprocesses", None)
        if not self.ryjin_inline_snapshot_loaded:
            if getattr(config.option, "inline_snapshot", None) is None and self.ryjin_inline_snapshot_default is not None:
                config.option.inline_snapshot = self.ryjin_inline_snapshot_default
            config.option.ryjin_inline_snapshot = getattr(config.option, "inline_snapshot", None)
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
            ("xdist_group", "group tests on the same worker (consolidated pytest-xdist)"),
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
        if (not config.pluginmanager.hasplugin("benchmark")) or eff_disable or eff_skip:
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


def _is_builtin_xdist_fixture_func(fn: Any) -> bool:
    raw = getattr(fn, "__func__", fn)
    return bool(getattr(fn, "_ryjin_builtin_xdist", False) or getattr(raw, "_ryjin_builtin_xdist", False))


def _make_xdist_compat_plugin(
    worker_id: str = "master",
    testrun_uid: str = "",
    worker_count: int = 1,
) -> Any:
    import pytest

    def _mark_builtin(fn: Any) -> Any:
        fn._ryjin_builtin_xdist = True
        return fn

    class _RyjinXdistCompatPlugin:
        _ryjin_internal_token = _INTERNAL_PLUGIN_TOKEN

        def __init__(self, wid: str, uid: str, n_workers: int) -> None:
            self._worker_id = wid
            self._testrun_uid = uid
            self._worker_count = max(1, int(n_workers))

        def pytest_configure(self, config: Any) -> None:
            config._ryjin_worker_id = self._worker_id
            config._ryjin_testrun_uid = self._testrun_uid
            if self._worker_count > 1:
                config.workerinput = {
                    "workerid": self._worker_id,
                    "workercount": self._worker_count,
                    "testrunuid": self._testrun_uid,
                    "follower_ident": f"test_{self._worker_id}",
                }

        @pytest.fixture(scope="session")
        @staticmethod
        @_mark_builtin
        def worker_id(request: Any) -> str:
            return str(getattr(request.config, "_ryjin_worker_id", "master"))

        @pytest.fixture(scope="session")
        @staticmethod
        @_mark_builtin
        def testrun_uid(request: Any) -> str:
            return str(getattr(request.config, "_ryjin_testrun_uid", ""))

    return _RyjinXdistCompatPlugin(worker_id, testrun_uid, worker_count)


def _apply_worker_xdist_identity(
    cfg: Any,
    sess: Any,
    wid_label: str,
    run_uid: str,
    set_env: bool,
    requested_workers: int,
) -> None:
    cfg._ryjin_worker_id = wid_label
    cfg._ryjin_testrun_uid = run_uid
    if requested_workers > 1:
        follower_ident = f"test_{wid_label}"
        cfg.workerinput = {
            "workerid": wid_label,
            "workercount": requested_workers,
            "testrunuid": run_uid,
            "follower_ident": follower_ident,
        }
        _sa_prov = sys.modules.get("sqlalchemy.testing.provision")
        if _sa_prov is not None:
            _sa_prov.FOLLOWER_IDENT = follower_ident
        else:
            for _pb_name in ("sqlalchemy.testing.plugin.plugin_base", "sqla_plugin_base"):
                _sa_pb = sys.modules.get(_pb_name)
                if _sa_pb is not None and hasattr(_sa_pb, "configure_follower"):
                    try:
                        _sa_pb.configure_follower(follower_ident)
                    except Exception:
                        pass
                    break
        _sa_cfg = sys.modules.get("sqlalchemy.testing.config")
        if _sa_cfg is not None:
            _sa_cfg.ident = follower_ident
            _sa_eng = sys.modules.get("sqlalchemy.testing.engines")
            _sa_ns = sys.modules.get("sqlalchemy.testing")
            if _sa_prov is not None and _sa_eng is not None and _sa_ns is not None:
                try:
                    for _sc in list(_sa_cfg.Config.all_configs()):
                        _old_db = getattr(_sc, "db", None)
                        if _old_db is None or getattr(_old_db, "name", None) != "sqlite":
                            continue
                        _new_url = _sa_prov.follower_url_from_main(_old_db.url, follower_ident)
                        _opts = dict(getattr(_sc, "db_opts", None) or {})
                        _new_eng = _sa_eng.testing_engine(_new_url, _opts)
                        _sa_prov.post_configure_engine(_new_url, _new_eng, follower_ident)
                        _sc.db = _new_eng
                        if _sc is getattr(_sa_cfg, "_current", None):
                            _sa_cfg.Config.set_as_current(_sc, _sa_ns)
                except Exception:
                    pass
    else:
        if hasattr(cfg, "workerinput"):
            try:
                delattr(cfg, "workerinput")
            except Exception:
                pass
        _sa_prov = sys.modules.get("sqlalchemy.testing.provision")
        if _sa_prov is not None:
            _sa_prov.FOLLOWER_IDENT = None
        _sa_cfg = sys.modules.get("sqlalchemy.testing.config")
        if _sa_cfg is not None:
            _sa_cfg.ident = None
    fm = getattr(sess, "_fixturemanager", None)
    if fm is not None:
        raw_fmap = getattr(fm, "_arg2node2fixturedefs", getattr(fm, "_arg2fixturedefs", {}))
        for fname in ("worker_id", "testrun_uid"):
            val = raw_fmap.get(fname)
            if isinstance(val, dict):
                for fds in val.values():
                    for fd in fds:
                        if _is_builtin_xdist_fixture_func(fd.func):
                            fd.cached_result = None
            elif val:
                for fd in val:
                    if _is_builtin_xdist_fixture_func(fd.func):
                        fd.cached_result = None
    if set_env:
        if requested_workers > 1:
            os.environ["PYTEST_XDIST_WORKER"] = wid_label
            os.environ["PYTEST_XDIST_WORKER_COUNT"] = str(requested_workers)
            if run_uid:
                os.environ["PYTEST_XDIST_TESTRUNUID"] = str(run_uid)
        else:
            os.environ.pop("PYTEST_XDIST_WORKER", None)
            os.environ.pop("PYTEST_XDIST_WORKER_COUNT", None)
            os.environ.pop("PYTEST_XDIST_TESTRUNUID", None)


BUILTIN_SAFE_PLUGINS = {
    "runner", "python", "unittest", "capturemanager", "logging-plugin", "warnings",
    "assertion", "nose", "tmpdir", "monkeypatch", "recwarn", "pastebin", "legacypath",
    "terminalreporter", "lfplugin", "nfplugin", "stepwiseplugin", "cacheprovider",
    "debugging", "faulthandler", "doctest", "junitxml", "setuponly", "setupplan",
    "threadexception", "unraisableexception", "marks", "mark", "main", "session", "skipping",
    "subtests",
}


_CONFTEST_HOOK_RE = re.compile(r"(?m)^(?:async\s+)?def\s+pytest_")
_PROC_GLOBAL_HAZARD_MARKERS = (
    "os.umask(",
    "os.chdir(",
    "monkeypatch.chdir(",
    "monkeypatch.setenv(",
    "monkeypatch.delenv(",
    "os.putenv(",
    "os.unsetenv(",
    "tracemalloc",
    "faulthandler",
    "time_machine",
    "_time_machine",
    "pytester",
    "testdir",
)
_ENV_MUTATING_METHODS = frozenset({
    "update",
    "pop",
    "setdefault",
    "clear",
    "popitem",
    "__setitem__",
    "__delitem__",
    "__ior__",
})


_HYP_SKIP_DIRS = frozenset({
    ".git", ".venv", "venv", "env", "__pycache__", "node_modules", "target",
    "build", "dist", "site", "docs", ".ryjin_cache", ".pytest_cache",
})


def _suite_references_hypothesis(
    root: Path,
    targets: list[str],
    ignores: list[str] | None,
    collected_rels: set[str] | None = None,
) -> bool:
    """Return True if Hypothesis is imported or referenced anywhere relevant to this run."""
    if "hypothesis" in sys.modules:
        return True
    root_real = os.path.realpath(str(root))
    norm_ignores = [
        ig.replace("\\", "/").strip().strip("./").rstrip("/")
        for ig in (ignores or ())
        if ig and ig.strip()
    ]
    norm_ignores = [ig for ig in norm_ignores if ig]

    def _is_ignored(rel_posix: str) -> bool:
        return any(rel_posix == ig or rel_posix.startswith(f"{ig}/") for ig in norm_ignores)

    target_rels: list[str] = []
    if collected_rels is None and targets:
        for t in targets:
            fp = t.split("::", 1)[0].strip()
            if not fp:
                continue
            rel = _normalize_rel_posix(fp, root_real).rstrip("/")
            if rel and rel != ".":
                target_rels.append(rel)

    def _in_target_scope(rel_posix: str, fname: str) -> bool:
        if collected_rels is not None:
            if _is_test_rel_path(rel_posix) and fname != "conftest.py":
                return rel_posix in collected_rels
            return True
        if not target_rels:
            return True
        if fname == "conftest.py" or not _is_test_rel_path(rel_posix):
            return True
        return any(rel_posix == tr or rel_posix.startswith(f"{tr}/") for tr in target_rels)

    for dirpath, dirnames, filenames in os.walk(root):
        rel_dir = _normalize_rel_posix(dirpath, root_real)
        if rel_dir == ".":
            rel_dir = ""
        kept_dirs: list[str] = []
        for dn in dirnames:
            if dn.startswith(".") or dn in _HYP_SKIP_DIRS:
                continue
            sub_rel = f"{rel_dir}/{dn}" if rel_dir else dn
            if sub_rel == "tests/data" or sub_rel.startswith("tests/data/") or _is_ignored(sub_rel):
                continue
            kept_dirs.append(dn)
        dirnames[:] = kept_dirs
        for fname in filenames:
            if not fname.endswith(".py"):
                continue
            rel_posix = f"{rel_dir}/{fname}" if rel_dir else fname
            if _is_ignored(rel_posix) or not _in_target_scope(rel_posix, fname):
                continue
            try:
                txt = Path(dirpath, fname).read_text(encoding="utf-8", errors="ignore")
            except OSError:
                return True
            if "hypothesis" in txt:
                return True
    return False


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
            if _CONFTEST_HOOK_RE.search(txt):
                return True
    return False


def _torch_cuda_initialized() -> bool:
    torch_mod = sys.modules.get("torch")
    if torch_mod is None:
        return False
    cuda = getattr(torch_mod, "cuda", None)
    is_init = getattr(cuda, "is_initialized", None)
    if callable(is_init):
        try:
            return bool(is_init())
        except Exception:
            return False
    return False


_WORKER_THREAD_CAP_KEYS = (
    "OMP_NUM_THREADS",
    "OPENBLAS_NUM_THREADS",
    "MKL_NUM_THREADS",
    "VECLIB_MAXIMUM_THREADS",
    "NUMEXPR_NUM_THREADS",
)


def _apply_worker_thread_caps(n_workers: int) -> None:
    if n_workers > 1:
        for key in _WORKER_THREAD_CAP_KEYS:
            os.environ.setdefault(key, "1")


def _should_prefer_cow_fork(requested_backend: str, has_conftest_hooks: bool = False) -> bool:
    del has_conftest_hooks
    return (
        requested_backend == "auto"
        and hasattr(os, "fork")
        and fcntl is not None
        and _process_threads_count() == 1
        and not _torch_cuda_initialized()
    )


_SO_PEP734_COMPAT_CACHE: dict[tuple[str, int, int], bool] = {}
_TOP_IMPORT_RE = re.compile(r"(?m)^\s*(?:import|from)\s+([A-Za-z_][A-Za-z0-9_]*)")


def _is_single_phase_so_file(so_path: str) -> bool:
    try:
        st = os.stat(so_path)
    except OSError:
        return False
    if st.st_size == 0:
        return False
    ckey = (so_path, st.st_mtime_ns, st.st_size)
    cached = _SO_PEP734_COMPAT_CACHE.get(ckey)
    if cached is not None:
        return cached
    is_single = False
    try:
        with open(so_path, "rb") as fh:
            with mmap.mmap(fh.fileno(), 0, access=mmap.ACCESS_READ) as mm:
                if mm.find(b"PyModule_Create2") != -1 and mm.find(b"PyModuleDef_Init") == -1:
                    is_single = True
    except Exception:
        is_single = False
    _SO_PEP734_COMPAT_CACHE[ckey] = is_single
    return is_single


def _check_referenced_single_phase_cext(root: Path, targets: list[str]) -> str | None:
    """Fast (< 2 ms) symbol scan of referenced `site-packages` `.so` files for single-phase C-extensions."""
    t_start = time.perf_counter()
    budget_s = 0.0018
    referenced_pkgs: set[str] = set()
    scan_files: list[Path] = []
    if targets:
        for t in targets:
            fp_part = t.split("::", 1)[0].strip()
            if not fp_part:
                continue
            cand = Path(fp_part) if os.path.isabs(fp_part) else (root / fp_part)
            if cand.is_file() and cand.suffix == ".py":
                scan_files.append(cand)
            elif cand.is_dir():
                for dp, dns, fns in os.walk(cand):
                    dns[:] = [d for d in dns if not d.startswith(".") and d != "__pycache__"]
                    for fn in fns:
                        if fn.endswith(".py"):
                            scan_files.append(Path(dp, fn))
                            if len(scan_files) >= 32:
                                break
                    if len(scan_files) >= 32:
                        break
    else:
        for sub in (root / "tests", root):
            if not sub.is_dir():
                continue
            for dp, dns, fns in os.walk(sub):
                dns[:] = [
                    d for d in dns
                    if not d.startswith(".")
                    and d not in ("__pycache__", "node_modules", "venv", "target", "dist", "build")
                    and not os.path.isfile(os.path.join(dp, d, "pyvenv.cfg"))
                ]
                for fn in fns:
                    if fn.endswith(".py"):
                        scan_files.append(Path(dp, fn))
                        if len(scan_files) >= 32:
                            break
                if len(scan_files) >= 32:
                    break
            if len(scan_files) >= 32:
                break

    stdlib_names = getattr(sys, "stdlib_module_names", frozenset())
    for sf in scan_files:
        if (time.perf_counter() - t_start) >= budget_s:
            break
        try:
            txt = sf.read_bytes()[:16384].decode("utf-8", "ignore")
        except OSError:
            continue
        for m in _TOP_IMPORT_RE.finditer(txt):
            pkg = m.group(1)
            if pkg and pkg not in stdlib_names and pkg not in ("pytest", "unittest"):
                referenced_pkgs.add(pkg)

    checked_sos: set[str] = set()
    for pkg in referenced_pkgs:
        if (time.perf_counter() - t_start) >= budget_s:
            break
        mod = sys.modules.get(pkg)
        cand_sos: list[str] = []
        if mod is not None:
            for mname, mobj in list(sys.modules.items()):
                if mobj is None or (mname != pkg and not mname.startswith(f"{pkg}.")):
                    continue
                mf = getattr(mobj, "__file__", None)
                if isinstance(mf, str) and mf.endswith(".so"):
                    norm = mf.replace("\\", "/")
                    if "site-packages" in norm or "dist-packages" in norm:
                        cand_sos.append(mf)
        else:
            try:
                spec = importlib.util.find_spec(pkg)
            except Exception:
                spec = None
            if spec is not None:
                if isinstance(spec.origin, str) and spec.origin.endswith(".so"):
                    norm = spec.origin.replace("\\", "/")
                    if "site-packages" in norm or "dist-packages" in norm:
                        cand_sos.append(spec.origin)
                elif spec.submodule_search_locations:
                    for loc in spec.submodule_search_locations:
                        norm_loc = str(loc).replace("\\", "/")
                        if "site-packages" not in norm_loc and "dist-packages" not in norm_loc:
                            continue
                        try:
                            with os.scandir(loc) as it_dir:
                                for ent in it_dir:
                                    if ent.name.endswith(".so") and ent.is_file():
                                        cand_sos.append(ent.path)
                        except OSError:
                            pass
        for so_p in cand_sos:
            if so_p in checked_sos:
                continue
            checked_sos.add(so_p)
            if (time.perf_counter() - t_start) >= budget_s:
                break
            if _is_single_phase_so_file(so_p):
                return (
                    f"module {pkg} ({os.path.basename(so_p)}) uses single-phase initialization "
                    "and does not support loading in subinterpreters"
                )
    return None


_FAST_ASGI_TLS = threading.local()
_FAST_ASGI_WORKER_ACTIVE = False
_FAST_ASGI_FINDER: Any = None


def _set_fast_asgi_worker_active(active: bool) -> None:
    global _FAST_ASGI_WORKER_ACTIVE
    _FAST_ASGI_WORKER_ACTIVE = bool(active)


def _fast_asgi_reset_runner() -> None:
    runner = getattr(_FAST_ASGI_TLS, "runner", None)
    _FAST_ASGI_TLS.runner = None
    if runner is not None:
        try:
            runner.__exit__(None, None, None)
        except Exception:
            pass


def _fast_asgi_get_runner() -> asyncio.Runner:
    runner = getattr(_FAST_ASGI_TLS, "runner", None)
    if runner is not None:
        try:
            if runner.get_loop().is_closed():
                _fast_asgi_reset_runner()
                runner = None
        except Exception:
            _fast_asgi_reset_runner()
            runner = None
    if runner is None:
        runner = asyncio.Runner()
        runner.__enter__()
        _FAST_ASGI_TLS.runner = runner
    return runner


def _fast_asgi_discard_portal() -> None:
    cm = getattr(_FAST_ASGI_TLS, "portal_cm", None)
    _FAST_ASGI_TLS.portal = None
    _FAST_ASGI_TLS.portal_cm = None
    if cm is not None:
        try:
            cm.__exit__(None, None, None)
        except Exception:
            pass


def _cleanup_fast_asgi_tls() -> None:
    _FAST_ASGI_TLS.runner_busy = False
    _FAST_ASGI_TLS.portal_in_use = False
    _fast_asgi_reset_runner()
    _fast_asgi_discard_portal()


@contextlib.contextmanager
def _fast_asgi_cached_portal() -> Any:
    import anyio.from_thread as _anyio_ft

    if getattr(_FAST_ASGI_TLS, "portal_in_use", False):
        with _anyio_ft.start_blocking_portal(backend="asyncio") as nested_portal:
            yield nested_portal
        return
    portal = getattr(_FAST_ASGI_TLS, "portal", None)
    if portal is None:
        cm = _anyio_ft.start_blocking_portal(backend="asyncio")
        portal = cm.__enter__()
        _FAST_ASGI_TLS.portal = portal
        _FAST_ASGI_TLS.portal_cm = cm
    _FAST_ASGI_TLS.portal_in_use = True
    try:
        yield portal
    except BaseException:
        _fast_asgi_discard_portal()
        raise
    finally:
        _FAST_ASGI_TLS.portal_in_use = False


def _patch_starlette_testclient(tc_mod: Any) -> bool:
    if tc_mod is None or getattr(tc_mod, "_ryjin_fast_asgi_patched", False):
        return bool(getattr(tc_mod, "_ryjin_fast_asgi_patched", False))
    # Starlette's streaming TestClient (`_TestClientResponseStream`) enforces true backpressure,
    # cancellation on response/client close, and non-blocking request reads incompatible with
    # buffered single-loop interception.
    if hasattr(tc_mod, "_TestClientResponseStream"):
        return False
    tc_cls = getattr(tc_mod, "TestClient", None)
    tr_cls = getattr(tc_mod, "_TestClientTransport", None)
    if tc_cls is None or tr_cls is None:
        return False
    orig_request = getattr(tc_cls, "request", None)
    orig_portal_factory = getattr(tc_cls, "_portal_factory", None)
    orig_handle_request = getattr(tr_cls, "handle_request", None)
    if not (callable(orig_request) and callable(orig_portal_factory) and callable(orig_handle_request)):
        return False
    try:
        req_params = list(inspect.signature(orig_request).parameters.keys())
        hr_params = list(inspect.signature(orig_handle_request).parameters.keys())
    except Exception:
        return False
    if req_params[:3] != ["self", "method", "url"] or hr_params[:2] != ["self", "request"]:
        return False

    from urllib.parse import unquote as _unquote
    _httpx = getattr(tc_mod, "httpx", None)
    if _httpx is None:
        import httpx as _httpx

    @contextlib.contextmanager
    def _fast_portal_factory(self: Any) -> Any:
        if getattr(self, "portal", None) is not None:
            yield self.portal
            return
        if (
            _FAST_ASGI_WORKER_ACTIVE
            and getattr(self, "async_backend", None) == {"backend": "asyncio", "backend_options": {}}
        ):
            with _fast_asgi_cached_portal() as portal:
                yield portal
            return
        with orig_portal_factory(self) as portal:
            yield portal

    def _fast_handle_request(self: Any, request: Any) -> Any:
        if not _FAST_ASGI_WORKER_ACTIVE:
            return orig_handle_request(self, request)
        scheme = getattr(getattr(request, "url", None), "scheme", None)
        if scheme not in ("http", "https"):
            return orig_handle_request(self, request)
        client_obj = getattr(getattr(self, "portal_factory", None), "__self__", None)
        if client_obj is None or getattr(client_obj, "portal", None) is not None:
            return orig_handle_request(self, request)
        if getattr(client_obj, "async_backend", None) != {"backend": "asyncio", "backend_options": {}}:
            return orig_handle_request(self, request)
        if getattr(_FAST_ASGI_TLS, "runner_busy", False):
            return orig_handle_request(self, request)
        if asyncio._get_running_loop() is not None:
            return orig_handle_request(self, request)

        if not (
            hasattr(self, "root_path")
            and hasattr(self, "app_state")
            and hasattr(self, "app")
            and hasattr(self, "raise_server_exceptions")
        ):
            return orig_handle_request(self, request)
        host = request.url.raw_host.decode(encoding="ascii")
        path = request.url.path
        raw_path = request.url.raw_path
        query = request.url.query.decode(encoding="ascii")
        default_port = 80 if scheme == "http" else 443
        port = request.url.port if request.url.port is not None else default_port
        if "host" in request.headers:
            headers: list[tuple[bytes, bytes]] = []
        else:
            headers = [(b"host", request.url.netloc)]
        headers += [(k.lower().encode(), v.encode()) for k, v in request.headers.multi_items()]

        scope: dict[str, Any] = {
            "type": "http",
            "http_version": "1.1",
            "method": request.method,
            "path": _unquote(path),
            "raw_path": raw_path.split(b"?", 1)[0],
            "root_path": self.root_path,
            "scheme": scheme,
            "query_string": query.encode(),
            "headers": headers,
            "client": getattr(self, "client", ("testclient", 50000)),
            "server": [host, port],
            "extensions": {"http.response.debug": {}, "http.response.trailers": {}},
            "state": self.app_state.copy(),
        }

        request_complete = False
        response_started = False
        body_complete = False
        trailers_expected = False
        trailers: list[tuple[bytes, bytes]] = []
        raw_kwargs: dict[str, Any] = {"stream": io.BytesIO()}
        debug_info: dict[str, Any] | None = None

        async def _drive() -> None:
            nonlocal request_complete, response_started, body_complete, trailers_expected, debug_info
            response_complete = asyncio.Event()

            async def receive() -> dict[str, Any]:
                nonlocal request_complete
                if request_complete:
                    if not response_complete.is_set():
                        await response_complete.wait()
                    return {"type": "http.disconnect"}
                body = request.read()
                if isinstance(body, str):
                    body_bytes: bytes = body.encode("utf-8")
                elif body is None:
                    body_bytes = b""
                elif isinstance(body, types.GeneratorType):
                    try:
                        chunk = body.send(None)
                        if isinstance(chunk, str):
                            chunk = chunk.encode("utf-8")
                        return {"type": "http.request", "body": chunk, "more_body": True}
                    except StopIteration:
                        request_complete = True
                        return {"type": "http.request", "body": b""}
                else:
                    body_bytes = body
                request_complete = True
                return {"type": "http.request", "body": body_bytes}

            async def send(message: dict[str, Any]) -> None:
                nonlocal response_started, body_complete, trailers_expected, debug_info
                mtype = message["type"]
                if mtype == "http.response.start":
                    assert not response_started, 'Received multiple "http.response.start" messages.'
                    raw_kwargs["status_code"] = message["status"]
                    raw_kwargs["headers"] = [
                        (k.decode(), v.decode()) for k, v in message.get("headers", [])
                    ]
                    response_started = True
                    trailers_expected = bool(message.get("trailers", False))
                elif mtype == "http.response.body":
                    assert response_started, 'Received "http.response.body" without "http.response.start".'
                    assert not response_complete.is_set(), 'Received "http.response.body" after response completed.'
                    assert not body_complete, 'Received "http.response.body" after body completed.'
                    body_chunk = message.get("body", b"")
                    more_body = bool(message.get("more_body", False))
                    if request.method != "HEAD":
                        raw_kwargs["stream"].write(body_chunk)
                    if not more_body:
                        raw_kwargs["stream"].seek(0)
                        body_complete = True
                        if not trailers_expected:
                            response_complete.set()
                elif mtype == "http.response.trailers":
                    assert trailers_expected, 'Received "http.response.trailers" without declaring trailers.'
                    assert body_complete, 'Received "http.response.trailers" before body completed.'
                    assert not response_complete.is_set(), 'Received "http.response.trailers" after response completed.'
                    trailers.extend(message.get("headers", []))
                    if not message.get("more_trailers", False):
                        response_complete.set()
                elif mtype == "http.response.debug":
                    debug_info = message["info"]

            await self.app(scope, receive, send)

        runner = _fast_asgi_get_runner()
        _FAST_ASGI_TLS.runner_busy = True
        try:
            runner.run(_drive(), context=contextvars.copy_context())
        except BaseException as exc:
            if self.raise_server_exceptions:
                raise exc
        finally:
            _FAST_ASGI_TLS.runner_busy = False
            _drain_runner_pending_tasks(runner, contextvars)
            try:
                loop = runner.get_loop()
                if (
                    loop.is_closed()
                    or loop.get_exception_handler() is not None
                    or loop.get_task_factory() is not None
                    or loop.get_debug()
                ):
                    _fast_asgi_reset_runner()
            except Exception:
                _fast_asgi_reset_runner()

        if self.raise_server_exceptions:
            assert response_started, "TestClient did not receive any response."
        elif not response_started:
            raw_kwargs = {
                "status_code": 500,
                "headers": [],
                "stream": io.BytesIO(),
            }

        raw_kwargs["stream"] = _httpx.ByteStream(raw_kwargs["stream"].read())
        response = _httpx.Response(**raw_kwargs, request=request)
        if trailers_expected:
            response.extensions["http.response.trailers"] = trailers
        if debug_info is not None:
            response.extensions["http.response.debug"] = debug_info
            if "template" in debug_info:
                response.template = debug_info["template"]  # type: ignore[attr-defined]
            if "context" in debug_info:
                response.context = debug_info["context"]  # type: ignore[attr-defined]
        return response

    tc_cls._portal_factory = _fast_portal_factory
    tr_cls.handle_request = _fast_handle_request
    orig_enter = getattr(tc_cls, "__enter__", None)
    _anyio_mod = getattr(tc_mod, "anyio", None)
    _stapled_cls = getattr(tc_mod, "StapledObjectStream", None)
    if (
        callable(orig_enter)
        and _anyio_mod is not None
        and _stapled_cls is not None
        and all(hasattr(tc_cls, attr) for attr in ("lifespan", "wait_startup", "wait_shutdown"))
    ):
        import math as _math

        def _fast_enter(self: Any) -> Any:
            if (
                not _FAST_ASGI_WORKER_ACTIVE
                or getattr(self, "portal", None) is not None
                or getattr(self, "async_backend", None) != {"backend": "asyncio", "backend_options": {}}
                or not hasattr(self, "_transport")
            ):
                return orig_enter(self)
            with contextlib.ExitStack() as stack:
                self.portal = portal = stack.enter_context(_fast_asgi_cached_portal())

                @stack.callback
                def reset_portal() -> None:
                    self.portal = None

                send = _anyio_mod.create_memory_object_stream(_math.inf)
                receive = _anyio_mod.create_memory_object_stream(_math.inf)
                for channel in (*send, *receive):
                    stack.callback(channel.close)
                self.stream_send = _stapled_cls(*send)
                self.stream_receive = _stapled_cls(*receive)
                self.task = portal.start_task_soon(self.lifespan)
                portal.call(self.wait_startup)

                @stack.callback
                def wait_shutdown() -> None:
                    portal.call(self.wait_shutdown)

                stack.callback(self._transport.close)
                self.exit_stack = stack.pop_all()
            return self

        tc_cls.__enter__ = _fast_enter
    tc_mod._ryjin_fast_asgi_patched = True
    return True


class _FastAsgiMetaPathFinder:
    def __init__(self) -> None:
        self._local = threading.local()

    def find_spec(self, fullname: str, path: Any, target: Any = None) -> Any:
        if fullname != "starlette.testclient" or getattr(self._local, "busy", False):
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
                        and hasattr(spec.loader, "exec_module")
                    ):
                        spec.loader = _PostExecLoader(spec.loader, _patch_starlette_testclient)
                    return spec
            return None
        finally:
            self._local.busy = False


def _install_fast_asgi_hook(no_fast_asgi: bool = False) -> None:
    global _FAST_ASGI_FINDER
    if no_fast_asgi or os.environ.get("RYJIN_NO_FAST_ASGI") == "1":
        return
    loaded = sys.modules.get("starlette.testclient")
    if loaded is not None:
        _patch_starlette_testclient(loaded)
    if _FAST_ASGI_FINDER is None:
        _FAST_ASGI_FINDER = _FastAsgiMetaPathFinder()
    if _FAST_ASGI_FINDER not in sys.meta_path:
        sys.meta_path.insert(0, _FAST_ASGI_FINDER)


def _file_has_proc_global_hazard(path: str) -> bool:
    if not path.endswith(".py"):
        return True
    try:
        src = Path(path).read_text(encoding="utf-8", errors="ignore")
    except OSError:
        return True
    if any(marker in src for marker in _PROC_GLOBAL_HAZARD_MARKERS):
        return True
    if "environ" not in src:
        return False
    try:
        tree = ast.parse(src)
    except SyntaxError:
        return True
    os_aliases = {"os"}
    env_aliases: set[str] = set()
    for node in ast.walk(tree):
        if isinstance(node, ast.Import):
            for alias in node.names:
                if alias.name == "os":
                    os_aliases.add(alias.asname or "os")
        elif isinstance(node, ast.ImportFrom) and node.level == 0 and node.module == "os":
            for alias in node.names:
                if alias.name == "environ":
                    env_aliases.add(alias.asname or "environ")

    def _is_env_expr(expr: ast.AST) -> bool:
        if isinstance(expr, ast.Name):
            return expr.id in env_aliases
        if isinstance(expr, ast.Attribute) and expr.attr == "environ":
            return isinstance(expr.value, ast.Name) and expr.value.id in os_aliases
        return False

    def _is_run_in_subprocess(dec: ast.AST) -> bool:
        if isinstance(dec, ast.Name):
            return dec.id == "run_in_subprocess"
        if isinstance(dec, ast.Attribute):
            return dec.attr == "run_in_subprocess"
        if isinstance(dec, ast.Call):
            return _is_run_in_subprocess(dec.func)
        return False

    def _scan_node(node: ast.AST) -> bool:
        if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)):
            if any(_is_run_in_subprocess(d) for d in node.decorator_list):
                return False
        if isinstance(node, ast.Subscript) and isinstance(node.ctx, (ast.Store, ast.Del)):
            if _is_env_expr(node.value):
                return True
        elif isinstance(node, ast.AugAssign) and _is_env_expr(node.target):
            return True
        elif isinstance(node, ast.Call) and isinstance(node.func, ast.Attribute):
            if node.func.attr in _ENV_MUTATING_METHODS and _is_env_expr(node.func.value):
                return True
        for child in ast.iter_child_nodes(node):
            if _scan_node(child):
                return True
        return False

    return _scan_node(tree)


def _make_sessionfinish_failure(exc: Any) -> dict[str, Any]:
    exc_type = type(exc).__name__ if isinstance(exc, BaseException) else "SessionFinishError"
    return {
        "node_id": "<sessionfinish>",
        "duration_ms": 0.0,
        "stage": "teardown",
        "exc_type": exc_type,
        "hit_project_code": False,
        "longrepr": _scrub_secrets_in_text(str(exc)),
    }


def _build_collection_error_response(
    backend_label: str,
    raw_failures: list[Any],
    collect_ms: float,
    root_real: str,
    llm: bool = False,
    llm_full_tb: bool = False,
    include_snapshot_updates: bool = True,
    include_phase_durations: bool = False,
) -> dict[str, Any]:
    formatted = _format_collection_failures(
        raw_failures,
        collect_ms,
        root_real,
        llm=llm,
        llm_full_tb=llm_full_tb,
    )
    resp: dict[str, Any] = {
        "ok": True,
        "collection_error": True,
        "backend_used": backend_label,
        "workers_used": 1,
        "passed": 0,
        "failed": max(1, len(formatted)),
        "skipped": 0,
        "failures": formatted,
        "probes": [],
        "cov_files_hit": 0,
        "cov_lines_hit": 0,
        "cov_file_lines": {},
        "branch_arcs": {},
        "dyn_reach": {},
        "file_durations_ms": {},
        "reruns": 0,
        "flaky": 0,
        "test_cases": [],
        "collect_ms": collect_ms,
        "exec_ms": 0.0,
        "sym_cases": 0,
        "direct_cases": 0,
        "maxfail_reached": False,
        "cleared_lastfailed": [],
    }
    if include_snapshot_updates:
        resp["snapshot_updates"] = []
    if include_phase_durations:
        resp["phase_durations"] = []
        resp["hidden_durations"] = 0
    return resp


def _resolve_effective_dist(
    root: Path,
    dist: str | None,
    override_ini: list[str] | None = None,
    config_file: str | None = None,
) -> str | None:
    if dist is not None:
        return dist
    eff: str | None = None
    ao_toks = _read_active_addopts_tokens(root, override_ini=override_ini, config_file=config_file)
    i_ao = 0
    while i_ao < len(ao_toks):
        tok = ao_toks[i_ao]
        if tok == "--dist" and i_ao + 1 < len(ao_toks):
            eff = ao_toks[i_ao + 1]
            i_ao += 2
            continue
        if tok.startswith("--dist="):
            eff = tok.split("=", 1)[1]
        i_ao += 1
    return eff


def _resolve_effective_import_mode(
    root: Path,
    import_mode: str | None,
    override_ini: list[str] | None = None,
    config_file: str | None = None,
) -> str | None:
    if import_mode is not None:
        return import_mode
    eff: str | None = None
    ao_toks = _read_active_addopts_tokens(root, override_ini=override_ini, config_file=config_file)
    i_ao = 0
    while i_ao < len(ao_toks):
        tok = ao_toks[i_ao]
        if tok == "--import-mode" and i_ao + 1 < len(ao_toks):
            eff = ao_toks[i_ao + 1]
            i_ao += 2
            continue
        if tok.startswith("--import-mode="):
            eff = tok.split("=", 1)[1]
        i_ao += 1
    return eff


def _read_configured_pythonpath(
    root: Path,
    override_ini: list[str] | None = None,
    config_file: str | None = None,
) -> list[str]:
    entries: list[str] = []
    for ov in override_ini or ():
        if "=" in ov:
            k, v = ov.split("=", 1)
            if k.strip() == "pythonpath":
                entries.extend(v.split())
    if entries:
        return entries

    def _read_ini_pp(path: Path) -> list[str]:
        import configparser

        cp = configparser.ConfigParser()
        try:
            cp.read(path, encoding="utf-8")
        except Exception:
            return []
        for sec in ("pytest", "tool:pytest"):
            if cp.has_option(sec, "pythonpath"):
                raw = cp.get(sec, "pythonpath", fallback="")
                return [tok for tok in raw.split() if tok]
        return []

    def _read_toml_pp(path: Path) -> list[str]:
        try:
            import tomllib

            data = tomllib.loads(path.read_text(encoding="utf-8"))
        except Exception:
            return []
        pytest_tbl = (data.get("tool") or {}).get("pytest") or {}
        ini_tbl = pytest_tbl.get("ini_options") if isinstance(pytest_tbl.get("ini_options"), dict) else {}
        val = ini_tbl.get("pythonpath") if "pythonpath" in ini_tbl else pytest_tbl.get("pythonpath")
        if isinstance(val, list):
            return [str(x).strip() for x in val if isinstance(x, str) and x.strip()]
        if isinstance(val, str):
            return [tok for tok in val.split() if tok]
        return []

    if config_file:
        cf = Path(config_file)
        if not cf.is_absolute():
            cf = root / cf
        if cf.is_file():
            return _read_toml_pp(cf) if cf.suffix == ".toml" else _read_ini_pp(cf)
    for name in ("pytest.ini", ".pytest.ini", "pyproject.toml", "tox.ini", "setup.cfg"):
        cand = root / name
        if not cand.is_file():
            continue
        found = _read_toml_pp(cand) if name == "pyproject.toml" else _read_ini_pp(cand)
        if found:
            return found
    return []


def _spec_resolves_outside_dir(spec: Any, excluded_real: str) -> bool:
    if spec is None:
        return False
    # Ignore PEP 420 namespace/data-only directories (e.g. `site-packages/pkg/resources/`).
    if getattr(spec, "loader", None) is None and getattr(spec, "origin", None) is None:
        return False
    ex_cmp = os.path.normcase(excluded_real).rstrip(os.sep)
    ex_pre = ex_cmp + os.sep

    def _is_outside(p_val: Any) -> bool:
        if not isinstance(p_val, (str, os.PathLike)):
            return False
        try:
            raw = os.fspath(p_val)
        except TypeError:
            return False
        if not isinstance(raw, str) or not raw or raw in ("built-in", "frozen"):
            return False
        rp = os.path.normcase(os.path.realpath(raw))
        return not (rp == ex_cmp or rp.startswith(ex_pre))

    if _is_outside(getattr(spec, "origin", None)):
        return True
    locs = getattr(spec, "submodule_search_locations", None)
    if locs:
        for loc in locs:
            if _is_outside(loc):
                return True
    return False


def _configure_sys_path(
    root: Path,
    import_mode: str | None = None,
    no_src_path: bool = False,
    override_ini: list[str] | None = None,
    config_file: str | None = None,
) -> None:
    os.chdir(root)
    # Place non-package `tests/` helper directory on sys.path (e.g. Click's `from test_options import ...`)
    # unless importlib/append mode specifies isolated or trailing import precedence.
    tests_dir = root / "tests"
    if tests_dir.is_dir() and not (tests_dir / "__init__.py").exists():
        t_str = str(tests_dir)
        if t_str in sys.path:
            sys.path.remove(t_str)
        if import_mode not in ("importlib", "append"):
            sys.path.insert(0, t_str)

    configured_pp = _read_configured_pythonpath(root, override_ini=override_ini, config_file=config_file)
    for pp_entry in reversed(configured_pp):
        pp_path = Path(pp_entry)
        if not pp_path.is_absolute():
            pp_path = root / pp_path
        pp_str = str(pp_path)
        if pp_str in sys.path:
            sys.path.remove(pp_str)
        sys.path.insert(0, pp_str)

    r_str = str(root)
    if r_str in sys.path:
        sys.path.remove(r_str)
    sys.path.insert(0, r_str)

    src_dir = root / "src"
    root_real = os.path.realpath(str(root))
    src_real = os.path.realpath(str(src_dir)) if src_dir.is_dir() else ""
    explicit_src = bool(src_real) and any(
        os.path.realpath(str(Path(p) if Path(p).is_absolute() else (root / p))) == src_real
        for p in configured_pp
    )
    skip_src_dir = False
    src_pkg_names: list[str] = []
    if src_dir.is_dir():
        for child in src_dir.iterdir():
            if child.name.startswith(".") or child.name in ("tests", "testing", "test", "docs", "doc", "examples", "benchmarks"):
                continue
            pname = (
                child.stem
                if (child.is_file() and child.suffix == ".py")
                else (child.name if child.is_dir() and (child / "__init__.py").is_file() else None)
            )
            if pname:
                src_pkg_names.append(pname)
        if not explicit_src:
            if no_src_path or _is_env_truthy("RYJIN_NO_SRC_PATH"):
                skip_src_dir = True
            elif src_pkg_names:
                import importlib.machinery as _mach

                ext_search = [
                    p
                    for p in sys.path
                    if p and os.path.realpath(p) not in (root_real, src_real)
                ]
                for pname in src_pkg_names:
                    try:
                        ext_spec = _mach.PathFinder.find_spec(pname, ext_search)
                    except Exception:
                        ext_spec = None
                    if _spec_resolves_outside_dir(ext_spec, src_real):
                        skip_src_dir = True
                        break

    pkg_bases = [root]
    if src_dir.is_dir():
        s_str = str(src_dir)
        while s_str in sys.path:
            sys.path.remove(s_str)
        if not skip_src_dir:
            sys.path.insert(0, s_str)
            pkg_bases.insert(0, src_dir)
        else:
            src_cmp = os.path.normcase(src_real).rstrip(os.sep)
            src_pre = src_cmp + os.sep
            for pname in src_pkg_names:
                loaded_mod = sys.modules.get(pname)
                loaded_file = getattr(loaded_mod, "__file__", "") or ""
                if loaded_file:
                    lf_cmp = os.path.normcase(os.path.realpath(loaded_file))
                    if lf_cmp == src_cmp or lf_cmp.startswith(src_pre):
                        for k in [m for m in sys.modules if m == pname or m.startswith(f"{pname}.")]:
                            sys.modules.pop(k, None)
    # Evict any shadowing 3rd-party wheel with the same package name unless wheel precedence won.
    root_prefix = str(root)
    for base_d in pkg_bases:
        for child in base_d.iterdir():
            if child.name.startswith(".") or child.name in ("tests", "testing", "test", "docs", "doc", "examples", "benchmarks"):
                continue
            pkg_name = child.stem if (base_d != root and child.is_file() and child.suffix == ".py") else (
                child.name if child.is_dir() and (child / "__init__.py").is_file() else None
            )
            if skip_src_dir and base_d == root and pkg_name in src_pkg_names:
                continue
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


def _syrupy_installed() -> bool:
    try:
        return importlib.util.find_spec("syrupy") is not None
    except Exception:
        return False


_DEAD_SUBINTERPRETERS: list[Any] = []
_PYTEST11_SCAN_CACHE: dict[tuple[tuple[str, int], ...], tuple[tuple[str, str], ...]] = {}
DENYLIST_PYTEST11 = frozenset({
    "pytest_cov",
    "pytest_cov.plugin",
    "cov",
    "xdist",
    "xdist.plugin",
    "xdist.looponfail",
    "xdist.dession",
    "xdist.dsession",
    "pytest_xdist",
    "pytest_timeout",
    "timeout",
    "pytest_split",
    "split",
    "pytest_randomly",
    "randomly",
    "pytest_rerunfailures",
    "rerunfailures",
    "flaky",
    "pytest_env",
    "env",
    "pytest_dotenv",
    "dotenv",
    "pytest_sugar",
    "sugar",
    "pytest_clarity",
    "clarity",
    "pytest_instafail",
    "instafail",
    "pytest_tldr",
    "tldr",
    "pytest_icdiff",
    "icdiff",
})


def _normalize_plugin_key(name: str) -> str:
    return name.strip().lower().replace("-", "_")


def _plugin_key_variants(name: str, mod_path: str = "") -> set[str]:
    out: set[str] = set()
    for raw in (name, mod_path):
        clean = raw.strip()
        if not clean:
            continue
        low = clean.lower()
        norm = low.replace("-", "_")
        out.add(low)
        out.add(norm)
        top = norm.split(".", 1)[0]
        out.add(top)
        if top.startswith("pytest_"):
            out.add(top[7:])
        else:
            out.add(f"pytest_{top}")
    return out


def _is_denylisted_plugin(ep_name: str, ep_value: str) -> bool:
    mod_path = ep_value.split(":", 1)[0].strip().lower().replace("-", "_")
    name_norm = _normalize_plugin_key(ep_name)
    top_mod = mod_path.split(".", 1)[0]
    return (
        ep_name.strip().lower() in DENYLIST_PYTEST11
        or name_norm in DENYLIST_PYTEST11
        or mod_path in DENYLIST_PYTEST11
        or top_mod in DENYLIST_PYTEST11
    )


def _split_addopts_str(raw: Any) -> list[str]:
    import shlex
    if isinstance(raw, (list, tuple)):
        return [str(x) for x in raw]
    if not isinstance(raw, str) or not raw.strip():
        return []
    try:
        return shlex.split(raw, posix=os.name != "nt")
    except ValueError:
        return raw.split()


def _read_active_addopts_tokens(
    root: Path,
    override_ini: list[str] | None = None,
    config_file: str | None = None,
) -> list[str]:
    tokens: list[str] = []
    ov_addopts: str | None = None
    for raw_entry in (override_ini or ()):
        if "=" in raw_entry:
            k, v = raw_entry.split("=", 1)
            if k.strip() == "addopts":
                ov_addopts = v
    if ov_addopts is not None:
        tokens.extend(_split_addopts_str(ov_addopts))
    else:
        allow_pytest_toml = _pytest_major_version() >= 9
        candidates: list[tuple[str, Path]] = []
        if config_file:
            cfp = Path(config_file)
            if not cfp.is_absolute():
                cfp = root / cfp
            candidates.append((cfp.name, cfp))
        else:
            for cfg_name in _CONFIG_FILES:
                if not allow_pytest_toml and cfg_name in ("pytest.toml", ".pytest.toml"):
                    continue
                candidates.append((cfg_name, root / cfg_name))
        for cfg_name, cp_path in candidates:
            if not cp_path.is_file():
                continue
            if cfg_name in ("pytest.toml", ".pytest.toml") or (
                config_file and cfg_name != "pyproject.toml" and cp_path.suffix == ".toml"
            ):
                try:
                    import tomllib
                    data = tomllib.loads(cp_path.read_text(encoding="utf-8", errors="ignore"))
                    tbl = data.get("pytest") if allow_pytest_toml else None
                    if not isinstance(tbl, dict) and config_file and cfg_name not in ("pytest.toml", ".pytest.toml"):
                        raw_tp = data.get("tool", {}).get("pytest")
                        if isinstance(raw_tp, dict):
                            ini_sub = raw_tp.get("ini_options")
                            tbl = ini_sub if isinstance(ini_sub, dict) else (raw_tp if allow_pytest_toml else None)
                    if isinstance(tbl, dict) and "addopts" in tbl:
                        tokens.extend(_split_addopts_str(tbl["addopts"]))
                except Exception:
                    pass
                break
            if cfg_name == "pyproject.toml":
                try:
                    import tomllib
                    data = tomllib.loads(cp_path.read_text(encoding="utf-8", errors="ignore"))
                    pt = data.get("tool", {}).get("pytest", {})
                    if not isinstance(pt, dict):
                        continue
                    ini_opts = pt.get("ini_options")
                    has_ini = isinstance(ini_opts, dict)
                    if not has_ini and (not allow_pytest_toml or not pt):
                        continue
                    tbl = ini_opts if has_ini else pt
                    if "addopts" in tbl:
                        tokens.extend(_split_addopts_str(tbl["addopts"]))
                except Exception:
                    continue
                break
            section = "tool:pytest" if cfg_name == "setup.cfg" else "pytest"
            parser = configparser.ConfigParser(interpolation=None, strict=False)
            try:
                parser.read(cp_path, encoding="utf-8")
            except Exception:
                if cfg_name in ("pytest.ini", ".pytest.ini"):
                    break
                continue
            if parser.has_section(section):
                raw_ao = parser.get(section, "addopts", fallback=None)
                if raw_ao is not None:
                    tokens.extend(_split_addopts_str(raw_ao))
                break
            if cfg_name in ("pytest.ini", ".pytest.ini"):
                break
    env_ao = os.environ.get("PYTEST_ADDOPTS", "")
    if env_ao:
        tokens.extend(_split_addopts_str(env_ao))
    return tokens


def _parse_plugin_directives(
    root: Path,
    override_ini: list[str] | None = None,
    config_file: str | None = None,
    cli_plugins: list[str] | None = None,
) -> tuple[list[str], set[str], list[str], set[str]]:
    raw_args: list[str] = []
    ao_toks = _read_active_addopts_tokens(root, override_ini=override_ini, config_file=config_file)
    idx = 0
    while idx < len(ao_toks):
        tok = ao_toks[idx]
        if tok == "-p" and idx + 1 < len(ao_toks):
            raw_args.append(ao_toks[idx + 1])
            idx += 2
            continue
        if tok.startswith("-p="):
            raw_args.append(tok[3:])
        elif tok.startswith("-p") and len(tok) > 2:
            raw_args.append(tok[2:])
        idx += 1
    for p in (cli_plugins or ()):
        if p and p.strip():
            raw_args.append(p.strip())

    disabled_order: list[str] = []
    disabled_keys: set[str] = set()
    enabled_order: list[str] = []
    enabled_keys: set[str] = set()
    for arg in raw_args:
        clean = arg.strip()
        if not clean:
            continue
        if clean.startswith("no:"):
            name = clean[3:].strip()
            if not name:
                continue
            no_variants = _plugin_key_variants(name, name)
            enabled_order = [
                e for e in enabled_order if not (_plugin_key_variants(e, e) & no_variants)
            ]
            enabled_keys = {
                k for k in enabled_keys if not (_plugin_key_variants(k, k) & no_variants)
            }
            if name not in disabled_order:
                disabled_order.append(name)
            disabled_keys.update(no_variants)
        else:
            en_variants = _plugin_key_variants(clean, clean)
            disabled_order = [
                d for d in disabled_order if not (_plugin_key_variants(d, d) & en_variants)
            ]
            disabled_keys = {
                k for k in disabled_keys if not (_plugin_key_variants(k, k) & en_variants)
            }
            if clean not in enabled_order:
                enabled_order.append(clean)
            enabled_keys.update(en_variants)
    return disabled_order, disabled_keys, enabled_order, enabled_keys


def _scan_installed_pytest11_plugins(root: Path) -> tuple[tuple[str, str], ...]:
    root_key = _canonical_fs_key(str(root))
    cache_key_parts: list[tuple[str, int]] = []
    dirs_to_scan: list[str] = []
    seen_dirs: set[str] = set()
    for raw_dir in sys.path:
        if not isinstance(raw_dir, str) or not raw_dir:
            continue
        dkey = _canonical_fs_key(raw_dir)
        if dkey in seen_dirs:
            continue
        seen_dirs.add(dkey)
        try:
            st = os.stat(raw_dir)
        except OSError:
            continue
        if not os.path.isdir(raw_dir):
            continue
        cache_key_parts.append((dkey, st.st_mtime_ns))
        dirs_to_scan.append(raw_dir)

    cache_key = tuple(cache_key_parts)
    cached = _PYTEST11_SCAN_CACHE.get(cache_key)
    if cached is not None:
        return cached

    found: list[tuple[str, str]] = []
    seen_names: set[str] = set()
    for dpath in dirs_to_scan:
        try:
            with os.scandir(dpath) as it:
                meta_dirs = sorted(
                    (
                        ent.path
                        for ent in it
                        if ent.name.endswith((".dist-info", ".egg-info")) and ent.is_dir()
                    )
                )
        except OSError:
            continue
        for md in meta_dirs:
            ep_file = os.path.join(md, "entry_points.txt")
            if not os.path.isfile(ep_file):
                continue
            cp = configparser.ConfigParser(interpolation=None, strict=False, delimiters=("=",))
            cp.optionxform = str  # type: ignore[method-assign]
            try:
                cp.read(ep_file, encoding="utf-8")
            except Exception:
                continue
            if not cp.has_section("pytest11"):
                continue
            for ep_name, ep_val in cp.items("pytest11"):
                name = ep_name.strip()
                val = ep_val.strip()
                if not name or not val:
                    continue
                nkey = _normalize_plugin_key(name)
                if nkey in seen_names:
                    continue
                if _canonical_fs_key(dpath) == root_key and _is_denylisted_plugin(name, val):
                    continue
                seen_names.add(nkey)
                found.append((name, val))
    result = tuple(found)
    _PYTEST11_SCAN_CACHE[cache_key] = result
    return result


def _is_plugin_disabled(ep_name: str, ep_value: str, disabled_keys: set[str]) -> bool:
    if not disabled_keys:
        return False
    mod_path = ep_value.split(":", 1)[0].strip()
    return bool(_plugin_key_variants(ep_name, mod_path) & disabled_keys)


class _RyjinEntrypointLoader:
    """Loads auto-discovered `[pytest11]` entry points by canonical entry-point name
    with distribution metadata intact and without assertion-rewriting stdlib aliases.

    Defers entry-point imports until `consider_env()`, after pytest configures
    `pythonpath` and assertion rewriting and honors `addopts` autoload opt-outs."""

    _ryjin_internal_token = _INTERNAL_PLUGIN_TOKEN

    def __init__(self, names: list[str] | tuple[str, ...]) -> None:
        self._names = tuple(names)
        self._loaded = False

    def pytest_plugin_registered(self, plugin: Any, plugin_name: str, manager: Any) -> None:
        if plugin is not self or not self._names:
            return
        orig_consider_env = manager.consider_env

        def _deferred_consider_env() -> None:
            manager.consider_env = orig_consider_env
            try:
                if not self._loaded:
                    self._loaded = True
                    cfg_obj = manager.getplugin("pytestconfig")
                    known = getattr(cfg_obj, "known_args_namespace", None)
                    if not bool(getattr(known, "disable_plugin_autoload", False)):
                        for ep_name in self._names:
                            manager.load_setuptools_entrypoints("pytest11", name=ep_name)
            finally:
                orig_consider_env()

        manager.consider_env = _deferred_consider_env


def _discover_needed_plugins(
    root: Path,
    inline_snapshot_mode: str | None = None,
    has_empty_snapshot_call: bool = False,
    uses_inline_snapshot: bool = False,
    snapshot_update: bool = False,
    snapshot_warn_unused: bool = False,
    snapshot_details: bool = False,
    has_async_tests: bool = False,
    override_ini: list[str] | None = None,
    config_file: str | None = None,
    cli_plugins: list[str] | None = None,
    disable_plugin_autoload: bool = False,
    benchmark_disable: bool = False,
    benchmark_skip: bool = False,
    benchmark_only: bool = False,
) -> tuple[list[str], dict[str, Any]]:
    """Discover installed `[pytest11]` plugins via a cached `.dist-info/entry_points.txt` scan
    with a denylist for plugins replaced natively by ryjin, keeping `PYTEST_DISABLE_PLUGIN_AUTOLOAD=1`."""
    ao_toks = _read_active_addopts_tokens(root, override_ini=override_ini, config_file=config_file)
    if "--disable-plugin-autoload" in ao_toks:
        disable_plugin_autoload = True
    disabled_order, disabled_keys, enabled_order, enabled_keys = _parse_plugin_directives(
        root,
        override_ini=override_ini,
        config_file=config_file,
        cli_plugins=cli_plugins,
    )
    boot_args: list[str] = []
    entrypoint_names: list[str] = []
    added_keys: set[str] = set()
    active_iso_reason: str | None = None

    for dname in disabled_order:
        if _normalize_plugin_key(dname) != "xdist":
            boot_args.extend(["-p", f"no:{dname}"])

    def _record_iso_reason(spec: str, mod_path: str = "") -> None:
        nonlocal active_iso_reason
        if active_iso_reason is not None:
            return
        variants = _plugin_key_variants(spec, mod_path)
        if variants & {"time_machine", "_time_machine"}:
            active_iso_reason = "time_machine requires OS process isolation"
        elif variants & {"django", "pytest_django"}:
            active_iso_reason = "pytest_django requires OS process isolation"
        elif "pytester" in variants:
            active_iso_reason = "pytester requires OS process isolation"

    def _alias_keys(ep_name: str, ep_target: str = "") -> set[str]:
        out: set[str] = set()
        ep_clean = ep_name.strip()
        if ep_clean:
            out.add(ep_clean.lower())
            out.add(_normalize_plugin_key(ep_clean))
        tgt_clean = ep_target.strip()
        if tgt_clean:
            if ":" in tgt_clean:
                # Attribute entry points (`mod:attr1`, `mod:attr2`) are distinct plugins.
                out.add(tgt_clean.lower())
            else:
                out.add(tgt_clean.lower())
                out.add(_normalize_plugin_key(tgt_clean))
        return out

    def _add_entrypoint(ep_name: str, ep_target: str = "") -> None:
        mod_path = ep_target.split(":", 1)[0].strip()
        keys = _alias_keys(ep_name, ep_target)
        if (keys & added_keys) or _normalize_plugin_key(ep_name) == "xdist":
            return
        added_keys.update(keys)
        entrypoint_names.append(ep_name)
        _record_iso_reason(ep_name, mod_path)

    def _add_plugin(spec: str, mod_path: str = "") -> None:
        keys = _alias_keys(spec, mod_path)
        if (keys & added_keys) or _normalize_plugin_key(spec) == "xdist":
            return
        added_keys.update(keys)
        boot_args.extend(["-p", spec])
        _record_iso_reason(spec, mod_path)

    eff_snap_mode = (inline_snapshot_mode or "").strip()
    inline_explicit = bool(
        {"inline_snapshot", "inline_snapshot.pytest_plugin"} & enabled_keys
    )
    need_inline_snap = inline_explicit or bool(has_empty_snapshot_call) or (
        bool(eff_snap_mode) and eff_snap_mode != "disable"
    )
    inline_snapshot_loaded = False
    syrupy_loaded = False
    benchmark_loaded = False
    split_loaded = False
    randomly_loaded = False

    def _record_flags(ep_name: str, ep_value: str) -> None:
        nonlocal inline_snapshot_loaded, syrupy_loaded, benchmark_loaded, split_loaded, randomly_loaded
        mod_path = ep_value.split(":", 1)[0].strip()
        vars_set = _plugin_key_variants(ep_name, mod_path)
        if vars_set & {"inline_snapshot", "inline_snapshot.pytest_plugin"}:
            inline_snapshot_loaded = True
        if "syrupy" in vars_set:
            syrupy_loaded = True
        if vars_set & {"benchmark", "pytest_benchmark"}:
            benchmark_loaded = True
        if vars_set & {"split", "pytest_split"}:
            split_loaded = True
        if vars_set & {"randomly", "pytest_randomly"}:
            randomly_loaded = True

    eff_bench_suppress = (
        benchmark_disable
        or benchmark_skip
        or ("--benchmark-disable" in ao_toks)
        or ("--benchmark-skip" in ao_toks)
    )
    explicit_norm_keys = {_normalize_plugin_key(en) for en in enabled_order}
    if not disable_plugin_autoload:
        installed = _scan_installed_pytest11_plugins(root)
        for ep_name, ep_val in installed:
            mod_path = ep_val.split(":", 1)[0].strip()
            if _is_denylisted_plugin(ep_name, ep_val):
                continue
            if _is_plugin_disabled(ep_name, ep_val, disabled_keys):
                continue
            vars_set = _plugin_key_variants(ep_name, mod_path)
            if (vars_set & {"benchmark", "pytest_benchmark"}) and eff_bench_suppress:
                continue
            if (vars_set & {"inline_snapshot", "inline_snapshot.pytest_plugin"}) and not need_inline_snap:
                continue
            ep_norm = _normalize_plugin_key(ep_name)
            mod_norm = _normalize_plugin_key(mod_path)
            if ":" not in ep_val and mod_norm and mod_norm in explicit_norm_keys and ep_norm not in explicit_norm_keys:
                _add_plugin(mod_path, mod_path)
                added_keys.update(_alias_keys(ep_name, ep_val))
            else:
                _add_entrypoint(ep_name, ep_val)
            _record_flags(ep_name, ep_val)

        # Support stubbed/namespace modules in tests that lack `.dist-info/entry_points.txt`.
        if not syrupy_loaded and "syrupy" not in disabled_keys and "pytest_syrupy" not in disabled_keys:
            if _syrupy_installed():
                _add_plugin("syrupy", "syrupy")
                syrupy_loaded = True
        if not inline_snapshot_loaded and need_inline_snap and "inline_snapshot" not in disabled_keys:
            try:
                if importlib.util.find_spec("inline_snapshot") is not None:
                    _add_plugin("inline_snapshot.pytest_plugin", "inline_snapshot.pytest_plugin")
                    inline_snapshot_loaded = True
            except Exception:
                pass
        if active_iso_reason is None and "time_machine" not in disabled_keys:
            try:
                if importlib.util.find_spec("time_machine") is not None and (
                    "time_machine" in enabled_keys
                    or (
                        (root / "pyproject.toml").is_file()
                        and ("time_machine" in (root / "pyproject.toml").read_text(errors="ignore")
                             or "time-machine" in (root / "pyproject.toml").read_text(errors="ignore"))
                    )
                ):
                    _add_plugin("time_machine", "time_machine")
            except Exception:
                pass

        # Load self-hosted `[project.entry-points.pytest11]` plugins declared in pyproject.toml.
        pyproject = root / "pyproject.toml"
        if pyproject.is_file():
            py_txt = pyproject.read_text(errors="ignore")
            if "pytest11" in py_txt:
                try:
                    import tomllib
                    pdata = tomllib.loads(py_txt)
                    ep_11 = (
                        pdata.get("project", {}).get("entry-points", {}).get("pytest11", {})
                        or pdata.get("tool", {}).get("poetry", {}).get("plugins", {}).get("pytest11", {})
                    )
                    if isinstance(ep_11, dict):
                        for ep_name, target in ep_11.items():
                            if isinstance(target, str):
                                mod_path = target.split(":", 1)[0].strip()
                                if mod_path and not _is_plugin_disabled(ep_name, target, disabled_keys):
                                    if _is_denylisted_plugin(ep_name, target):
                                        continue
                                    _add_plugin(mod_path, mod_path)
                                    added_keys.update(_alias_keys(ep_name, mod_path))
                                    _record_flags(ep_name, target)
                except Exception:
                    pass

    # Forward explicit `-p <name>` directives from addopts / CLI (excluding consolidated plugins).
    for en in enabled_order:
        if _is_denylisted_plugin(en, en):
            continue
        _add_plugin(en, en)
        _record_flags(en, en)

    if syrupy_loaded:
        if snapshot_update:
            boot_args.append("--snapshot-update")
        if snapshot_warn_unused:
            boot_args.append("--snapshot-warn-unused")
        if snapshot_details:
            boot_args.append("--snapshot-details")
    if inline_snapshot_loaded and eff_snap_mode:
        boot_args.append(f"--inline-snapshot={eff_snap_mode}")
    if benchmark_disable:
        boot_args.append("--benchmark-disable")
    if benchmark_skip:
        boot_args.append("--benchmark-skip")
    if benchmark_only:
        boot_args.append("--benchmark-only")

    _, ao_disabled_keys, _, ao_enabled_keys = _parse_plugin_directives(
        root,
        override_ini=override_ini,
        config_file=config_file,
        cli_plugins=None,
    )
    timeout_in_addopts = bool({"timeout", "pytest_timeout"} & ao_enabled_keys) and not bool(
        {"timeout", "pytest_timeout"} & (ao_disabled_keys | disabled_keys)
    )
    timeout_loaded = False
    if timeout_in_addopts:
        try:
            timeout_loaded = importlib.util.find_spec("pytest_timeout") is not None
        except Exception:
            timeout_loaded = False
    return boot_args, {
        "entrypoint_names": entrypoint_names,
        "terminal_disabled": bool({"terminal", "terminalreporter"} & disabled_keys),
        "inline_snapshot_loaded": inline_snapshot_loaded,
        "syrupy_loaded": syrupy_loaded,
        "benchmark_loaded": benchmark_loaded,
        "split_loaded": split_loaded,
        "randomly_loaded": randomly_loaded,
        "timeout_loaded": timeout_loaded,
        "process_isolation_reason": active_iso_reason,
    }


def _resolve_item_retry_policy(item: Any, default_reruns: int, default_delay: float) -> tuple[int, float]:
    mk = item.get_closest_marker("flaky")
    if mk is None:
        return (max(0, int(default_reruns)), max(0.0, float(default_delay)))
    if "condition" in mk.kwargs:
        cond = mk.kwargs["condition"]
        if isinstance(cond, bool):
            if not cond:
                return (0, 0.0)
        elif isinstance(cond, str):
            safe_builtins = {
                "bool": bool,
                "int": int,
                "str": str,
                "len": len,
                "True": True,
                "False": False,
                "None": None,
            }
            if not eval(cond, {"__builtins__": safe_builtins, "os": os, "sys": sys, "platform": platform}, {}):
                return (0, 0.0)
        elif not cond:
            return (0, 0.0)
    r = int(default_reruns)
    d = float(default_delay)
    if len(mk.args) >= 1 and mk.args[0] is not None:
        r = int(mk.args[0])
    if len(mk.args) >= 2 and mk.args[1] is not None:
        d = float(mk.args[1])
    if "reruns" in mk.kwargs and mk.kwargs["reruns"] is not None:
        r = int(mk.kwargs["reruns"])
    if "reruns_delay" in mk.kwargs and mk.kwargs["reruns_delay"] is not None:
        d = float(mk.kwargs["reruns_delay"])
    return (max(0, r), max(0.0, d))


def _split_nodeid_for_junit(nodeid: str, path: str, root_real: str) -> tuple[str, str, str]:
    file_rel = _normalize_rel_posix(path, root_real) if path else ""
    if "::" not in nodeid:
        mod_dotted = file_rel[:-3] if file_rel.endswith(".py") else file_rel
        mod_dotted = mod_dotted.replace("/", ".")
        return (file_rel, mod_dotted, nodeid)
    bracket_idx = nodeid.find("[")
    if bracket_idx != -1:
        head = nodeid[:bracket_idx]
        tail = nodeid[bracket_idx:]
    else:
        head = nodeid
        tail = ""
    parts = head.split("::")
    if not file_rel:
        file_rel = parts[0].replace("\\", "/")
    mod_part = file_rel[:-3] if file_rel.endswith(".py") else file_rel
    mod_dotted = mod_part.replace("/", ".")
    rest = parts[1:]
    if not rest:
        return (file_rel, mod_dotted, tail or head)
    name = rest[-1] + tail
    class_parts = [p for p in rest[:-1] if p]
    classname = ".".join([mod_dotted, *class_parts]) if class_parts else mod_dotted
    return (file_rel, classname, name)


def _split_collect_nodeid_for_junit(nodeid: str, path: str, root_real: str) -> tuple[str, str]:
    if "::" not in nodeid:
        rel = nodeid.replace("\\", "/") if nodeid else (_normalize_rel_posix(path, root_real) if path else "")
        mod = rel[:-3] if rel.endswith(".py") else rel
        return ("", mod.replace("/", "."))
    _, classname, name = _split_nodeid_for_junit(nodeid, path, root_real)
    return (classname, name)


def _extract_skip_reason(report: Any) -> str:
    lr = getattr(report, "longrepr", None)
    if isinstance(lr, tuple) and len(lr) == 3:
        return str(lr[2])
    return str(getattr(report, "longreprtext", None) or lr or "")


def _extract_short_failure_message(raw_txt: str) -> str:
    if not raw_txt:
        return ""
    lines = [ln.strip() for ln in raw_txt.splitlines() if ln.strip()]
    for ln in reversed(lines):
        if ln.startswith("E "):
            return ln[2:].strip()[:240]
    return lines[-1][:240] if lines else ""


def _new_attempt_state() -> dict[str, Any]:
    return {
        "setup_failed": False,
        "setup_skipped": False,
        "setup_skip_msg": "",
        "call_outcome": None,
        "call_was_xfail": False,
        "call_skip_msg": "",
        "teardown_failed": False,
        "teardown_skipped": False,
        "teardown_was_xfail": False,
        "teardown_skip_msg": "",
        "subtest_failed": False,
        "subtest_skipped": 0,
        "attempt_failures": [],
        "non_retryable": False,
        "stdout": "",
        "stderr": "",
        "duration_s": 0.0,
        "has_call_capture": False,
    }


def _record_attempt_report(
    state: dict[str, Any],
    report: Any,
    build_fail_entry_fn: Any,
    record_phase_fn: Any = None,
) -> None:
    if type(report).__name__ == "SubtestReport":
        if report.failed:
            raw_txt = getattr(report, "longreprtext", None) or str(report.longrepr)
            entry = build_fail_entry_fn(report, prefix_txt="", track_pending=False)
            state["attempt_failures"].append((entry, raw_txt, "", True))
            state["subtest_failed"] = True
        elif report.skipped:
            state["subtest_skipped"] += 1
        return

    dur_s = float(getattr(report, "duration", 0.0) or 0.0)
    state["duration_s"] += dur_s
    when = getattr(report, "when", "call")
    if record_phase_fn is not None and when in ("setup", "call", "teardown"):
        record_phase_fn(dur_s, when, report.nodeid)
    if when == "call":
        state["stdout"] = getattr(report, "capstdout", "") or ""
        state["stderr"] = getattr(report, "capstderr", "") or ""
        state["has_call_capture"] = True
    elif not state["has_call_capture"]:
        out_s = getattr(report, "capstdout", "") or ""
        err_s = getattr(report, "capstderr", "") or ""
        if out_s:
            state["stdout"] = out_s
        if err_s:
            state["stderr"] = err_s

    if when == "setup":
        if report.skipped:
            state["setup_skipped"] = True
            if hasattr(report, "wasxfail"):
                state["call_was_xfail"] = True
                state["setup_skip_msg"] = str(getattr(report, "wasxfail", "") or "").removeprefix("reason: ")
            else:
                state["setup_skip_msg"] = _extract_skip_reason(report)
        elif report.failed:
            state["setup_failed"] = True
            raw_txt = f"error_setup: {getattr(report, 'longreprtext', None) or str(report.longrepr)}"
            entry = build_fail_entry_fn(report, prefix_txt="error_setup: ")
            state["attempt_failures"].append((entry, raw_txt, "", False))
    elif when == "call":
        state["call_outcome"] = report.outcome
        if hasattr(report, "wasxfail") and report.outcome in ("skipped", "xfailed"):
            state["call_was_xfail"] = True
            state["call_skip_msg"] = str(getattr(report, "wasxfail", "") or "").removeprefix("reason: ")
        elif report.outcome == "xfailed":
            state["call_was_xfail"] = True
            state["call_skip_msg"] = str(getattr(report, "wasxfail", "") or "").removeprefix("reason: ")
        elif report.outcome == "skipped":
            state["call_skip_msg"] = _extract_skip_reason(report)
        elif report.failed or report.outcome not in ("passed", "skipped", "xfailed"):
            raw_txt = getattr(report, "longreprtext", None) or str(report.longrepr)
            entry = build_fail_entry_fn(report, prefix_txt="")
            state["attempt_failures"].append((entry, raw_txt, "", False))
    elif when == "teardown":
        if report.skipped:
            state["teardown_skipped"] = True
            if hasattr(report, "wasxfail"):
                state["teardown_was_xfail"] = True
                state["teardown_skip_msg"] = str(getattr(report, "wasxfail", "") or "").removeprefix("reason: ")
            else:
                state["teardown_skip_msg"] = _extract_skip_reason(report)
        elif report.failed:
            state["teardown_failed"] = True
            raw_txt = f"error_teardown: {getattr(report, 'longreprtext', None) or str(report.longrepr)}"
            entry = build_fail_entry_fn(report, prefix_txt="error_teardown: ")
            state["attempt_failures"].append((entry, raw_txt, "", False))


def _record_attempt_exception(
    state: dict[str, Any],
    entry: dict[str, Any] | None,
    exc_type: Any,
    exc_val: Any,
) -> None:
    if isinstance(exc_type, type) and issubclass(exc_type, (KeyboardInterrupt, SystemExit)):
        state["non_retryable"] = True
    exc_str = f"{getattr(exc_type, '__name__', str(exc_type))}: {exc_val}"
    if entry is None:
        return
    af = state["attempt_failures"]
    for idx_f, (f_entry, raw_txt, _old_exc, is_sub) in enumerate(af):
        if f_entry is entry:
            af[idx_f] = (f_entry, raw_txt, exc_str, is_sub)
            break


def _matches_only_rerun(attempt_failures: list[tuple[dict[str, Any], str, str, bool]], compiled_only_rerun: list[re.Pattern[str]]) -> bool:
    if not compiled_only_rerun:
        return True
    for _, raw_txt, exc_str, _ in attempt_failures:
        for pat in compiled_only_rerun:
            if (exc_str and pat.search(exc_str)) or (raw_txt and pat.search(raw_txt)):
                return True
    return False


def _reset_failed_setup_state(sess: Any, it: Any) -> None:
    setupstate = getattr(sess, "_setupstate", None)
    if setupstate is not None and isinstance(getattr(setupstate, "stack", None), dict):
        for node, val in list(setupstate.stack.items()):
            if isinstance(val, tuple) and len(val) >= 2 and val[1] is not None:
                # Clear the cached failure tuple while keeping the collector registered so
                # pytest does not lose collector stash entries or skip teardown on later items.
                setupstate.stack[node] = (val[0], None)

    def _clear_failed_fds(fds: Any) -> None:
        for fd in fds:
            cr = getattr(fd, "cached_result", None)
            if isinstance(cr, tuple) and len(cr) >= 3 and cr[2] is not None:
                fd.cached_result = None
                fins = getattr(fd, "_finalizers", None)
                if isinstance(fins, list) and fins:
                    while fins:
                        fin = fins.pop()
                        try:
                            fin()
                        except Exception:
                            pass

    fi = getattr(it, "_fixtureinfo", None)
    if fi is not None:
        for fds in getattr(fi, "name2fixturedefs", {}).values():
            _clear_failed_fds(fds)
    fm = getattr(sess, "_fixturemanager", None)
    if fm is not None:
        raw_fmap = getattr(fm, "_arg2node2fixturedefs", getattr(fm, "_arg2fixturedefs", {}))
        for val in raw_fmap.values():
            if isinstance(val, dict):
                for fds in val.values():
                    _clear_failed_fds(fds)
            else:
                _clear_failed_fds(val)


def _run_item_with_retry(
    cfg: Any,
    sess: Any,
    it: Any,
    nxt: Any,
    rec: Any,
    item_reruns: int,
    item_delay: float,
    compiled_only_rerun: list[re.Pattern[str]],
    emit_test_cases: bool,
    root_real: str,
    counts: list[int],
    failures: list[dict[str, Any]],
    test_cases: list[dict[str, Any]],
    prog_batcher: _ProgressBatcher | None = None,
    item_rel: str = "",
    item_hit_project: list[bool] | None = None,
) -> tuple[int, int]:
    from _pytest.outcomes import Exit as _PytestExit

    retries_used = 0
    rerun_traces: list[str] = []
    final_state: dict[str, Any] = _new_attempt_state()
    final_wall_ms = 0.0

    for attempt in range(item_reruns + 1):
        if item_hit_project is not None:
            item_hit_project[0] = False
        # Keep session-scoped fixtures alive across retries while tearing down function-scoped ones.
        eff_nxt = (nxt if nxt is not None else sess) if attempt < item_reruns else nxt
        state = rec.begin_attempt()
        t_att0 = time.perf_counter()
        try:
            cfg.hook.pytest_runtest_protocol(item=it, nextitem=eff_nxt)
        except (KeyboardInterrupt, SystemExit, _PytestExit):
            rec.end_attempt()
            raise
        finally:
            final_wall_ms = (time.perf_counter() - t_att0) * 1000.0
            rec.end_attempt()
        final_state = state
        if (
            not state["attempt_failures"]
            or state["non_retryable"]
            or attempt >= item_reruns
            or not _matches_only_rerun(state["attempt_failures"], compiled_only_rerun)
        ):
            if nxt is None and eff_nxt is not None and sess._setupstate.stack:
                from _pytest.runner import CallInfo

                t_td0 = time.perf_counter()
                td_call = CallInfo.from_call(
                    lambda: sess._setupstate.teardown_exact(None),
                    when="teardown",
                )
                final_wall_ms += (time.perf_counter() - t_td0) * 1000.0
                final_state["duration_s"] += float(getattr(td_call, "duration", 0.0) or 0.0)
                if td_call.excinfo is not None:
                    final_state["teardown_failed"] = True
                    rep = cfg.hook.pytest_runtest_makereport(item=it, call=td_call)
                    raw_txt = f"error_teardown: {getattr(rep, 'longreprtext', None) or str(rep.longrepr)}"
                    entry = rec.build_fail_entry(rep, prefix_txt="error_teardown: ", track_pending=False)
                    exc_type = td_call.excinfo.type
                    exc_val = td_call.excinfo.value
                    exc_str = f"{getattr(exc_type, '__name__', str(exc_type))}: {exc_val}"
                    final_state["attempt_failures"].append((entry, raw_txt, exc_str, False))
                    if isinstance(exc_type, type) and issubclass(exc_type, (KeyboardInterrupt, SystemExit)):
                        final_state["non_retryable"] = True
            break
        trace_parts = [raw_txt or exc_str for _e, raw_txt, exc_str, _sub in state["attempt_failures"]]
        rerun_traces.append(f"attempt {attempt + 1}/{item_reruns + 1}:\n" + "\n".join(trace_parts))
        retries_used += 1
        if item_delay > 0.0:
            time.sleep(item_delay)
        if state["setup_failed"]:
            _reset_failed_setup_state(sess, it)
        if hasattr(it, "_report_sections"):
            it._report_sections.clear()
        if hasattr(it, "_initrequest"):
            it._initrequest()

    counts[1] += final_state["subtest_skipped"]
    for entry, _raw_txt, _exc_str, is_sub in final_state["attempt_failures"]:
        if retries_used > 0 and not is_sub:
            entry["reruns"] = retries_used
        failures.append(entry)

    flaky_inc = 0
    call_out = final_state["call_outcome"]
    p_inc = 0
    s_inc = int(final_state["subtest_skipped"])
    if call_out == "passed":
        counts[0] += 1
        p_inc = 1
        if retries_used > 0 and not final_state["attempt_failures"]:
            flaky_inc = 1
    elif call_out == "skipped":
        counts[1] += 1
        s_inc += 1
    elif call_out == "xfailed":
        counts[2] += 1
        s_inc += 1
    elif final_state["setup_skipped"]:
        counts[1] += 1
        s_inc += 1
    if final_state["teardown_skipped"]:
        if final_state["teardown_was_xfail"]:
            counts[2] += 1
        else:
            counts[1] += 1
        s_inc += 1

    if prog_batcher is not None:
        prog_batcher.record(
            passed=p_inc,
            failed=len(final_state["attempt_failures"]),
            skipped=s_inc,
            reruns=retries_used,
            file=item_rel,
        )

    if emit_test_cases:
        if final_state["setup_failed"] or final_state["teardown_failed"]:
            outcome = "error"
        elif final_state["attempt_failures"]:
            outcome = "failed"
        elif final_state["call_was_xfail"] or final_state["teardown_was_xfail"]:
            outcome = "xfailed"
        elif final_state["setup_skipped"] or call_out == "skipped" or final_state["teardown_skipped"]:
            outcome = "skipped"
        else:
            outcome = "passed"
        file_rel, classname, name = _split_nodeid_for_junit(it.nodeid, str(it.path), root_real)
        dur_ms = round(final_state["duration_s"] * 1000.0, 2) if final_state["duration_s"] > 0.0 else round(final_wall_ms, 2)
        if outcome in ("failed", "error"):
            first_entry, first_raw, first_exc, _ = final_state["attempt_failures"][0]
            longrepr_val = first_entry.get("longrepr") or first_raw
            msg = first_exc or _extract_short_failure_message(first_raw)
        elif outcome == "xfailed":
            msg = final_state["call_skip_msg"] or final_state["setup_skip_msg"] or final_state["teardown_skip_msg"]
            longrepr_val = ""
        elif outcome == "skipped":
            skip_msg = final_state["call_skip_msg"] or final_state["setup_skip_msg"] or final_state["teardown_skip_msg"]
            msg = skip_msg
            longrepr_val = skip_msg
        else:
            msg = ""
            longrepr_val = ""
        tc: dict[str, Any] = {
            "node_id": it.nodeid,
            "file": file_rel,
            "classname": classname,
            "name": name,
            "status": outcome,
            "duration_ms": dur_ms,
            "retries": retries_used,
            "flaky": bool(flaky_inc),
            "message": _scrub_secrets_in_text(msg[:500]) if msg else None,
            "trace": _scrub_secrets_in_text(longrepr_val) if longrepr_val else None,
            "stdout": _scrub_secrets_in_text(final_state["stdout"]) if final_state["stdout"] else None,
            "stderr": _scrub_secrets_in_text(final_state["stderr"]) if final_state["stderr"] else None,
            "rerun_traces": [_scrub_secrets_in_text(rt) for rt in rerun_traces],
        }
        test_cases.append(tc)

    return retries_used, flaky_inc


_BLOCKED_DIRECT_MARKERS = frozenset({
    "skip", "skipif", "xfail", "flaky", "time_machine", "freeze_time",
})
_BLOCKED_CLS_HOOKS = (
    "setup_class", "teardown_class", "setup_method", "teardown_method", "setUp", "tearDown",
)
_BLOCKED_MOD_HOOKS = (
    "setup_module", "teardown_module", "setup_function", "teardown_function",
    "setUpModule", "tearDownModule",
)


def _is_plain_asyncio_backend(val: Any) -> bool:
    if val == "asyncio":
        return True
    return isinstance(val, tuple) and len(val) == 2 and val[0] == "asyncio" and not val[1]


async def _drain_cancelled_tasks(tasks: list[Any]) -> None:
    await asyncio.gather(*tasks, return_exceptions=True)


def _drain_runner_pending_tasks(runner: Any, ctxvars_mod: Any) -> None:
    loop = runner.get_loop()
    if loop.is_closed():
        return
    pending = [tk for tk in asyncio.all_tasks(loop) if not tk.done()]
    if not pending:
        return
    for tk in pending:
        tk.cancel()
    try:
        runner.run(_drain_cancelled_tasks(pending), context=ctxvars_mod.Context())
    except BaseException:
        pass


def _is_positive_or_invalid_timeout(raw: Any) -> bool:
    if raw is None or raw is False:
        return False
    text = str(raw).strip()
    if not text:
        return False
    try:
        return float(text) > 0.0
    except ValueError:
        return True


def _has_active_pytest_timeout(cfg: Any) -> bool:
    if hasattr(cfg.hook, "pytest_timeout_set_timer"):
        for impl in cfg.hook.pytest_timeout_set_timer.get_hookimpls():
            if (getattr(impl.function, "__module__", "") or "") != "pytest_timeout":
                return True
    if _is_positive_or_invalid_timeout(os.environ.get("PYTEST_TIMEOUT")):
        return True
    opt = getattr(cfg, "option", None)
    if _is_positive_or_invalid_timeout(getattr(opt, "timeout", None)):
        return True
    try:
        if _is_positive_or_invalid_timeout(cfg.getini("timeout")):
            return True
    except (ValueError, KeyError):
        pass
    return False


def _has_blocking_pytest_timeout_feature(cfg: Any) -> bool:
    for hname in ("pytest_timeout_set_timer", "pytest_timeout_cancel_timer"):
        hook = getattr(cfg.hook, hname, None)
        if hook is None:
            continue
        for impl in hook.get_hookimpls():
            if (getattr(impl.function, "__module__", "") or "") != "pytest_timeout":
                return True
    if _is_positive_or_invalid_timeout(os.environ.get("PYTEST_SESSION_TIMEOUT")):
        return True
    opt = getattr(cfg, "option", None)
    if _is_positive_or_invalid_timeout(getattr(opt, "session_timeout", None)):
        return True
    try:
        if _is_positive_or_invalid_timeout(cfg.getini("session_timeout")):
            return True
    except (ValueError, KeyError):
        pass
    return False


_BUILTIN_AUTOUSE_OK = frozenset()
_PYTEST_ASYNCIO_NON_FN_RUNNERS = frozenset({
    "_class_scoped_runner",
    "_module_scoped_runner",
    "_package_scoped_runner",
    "_session_scoped_runner",
})
_PYTEST_ASYNCIO_FN_RUNNERS = frozenset({
    "_function_scoped_runner",
    "event_loop",
})


def _is_identity_anyio_backend_fixture(name2fds: Any) -> bool:
    fds = name2fds.get("anyio_backend")
    if not fds:
        return False
    fd = fds[-1]
    ffn = fd.func
    if getattr(ffn, "__name__", "") == "get_direct_param_fixture_func" and fd.params is None:
        return True
    if (getattr(ffn, "__module__", "") or "").startswith("anyio.") and tuple(getattr(fd, "argnames", ())) == ("request",):
        return True
    if not inspect.isfunction(ffn) or tuple(getattr(fd, "argnames", ())) != ("request",):
        return False
    co = ffn.__code__
    if (
        co.co_argcount != 1
        or co.co_kwonlyargcount != 0
        or (co.co_flags & (inspect.CO_VARARGS | inspect.CO_VARKEYWORDS | inspect.CO_GENERATOR | inspect.CO_COROUTINE | inspect.CO_ASYNC_GENERATOR))
    ):
        return False
    ops = [(i.opname, i.argval) for i in dis.get_instructions(co) if i.opname not in ("RESUME", "NOP")]
    return (
        len(ops) == 3
        and ops[0][0] in ("LOAD_FAST", "LOAD_FAST_BORROW")
        and ops[0][1] == "request"
        and ops[1] == ("LOAD_ATTR", "param")
        and ops[2][0] == "RETURN_VALUE"
    )


def _has_non_function_loop_scope(obj: Any) -> bool:
    for attr in ("loop_scope", "_loop_scope", "_pytest_asyncio_loop_scope"):
        lscope = getattr(obj, attr, None)
        if lscope is not None and lscope != "function":
            return True
    return False


def _effective_pa_fixture_loop_scope(cfg: Any, fd: Any, ffn: Any, raw_fx_fn: Any) -> str:
    for obj in (ffn, raw_fx_fn, fd):
        for attr in ("loop_scope", "_loop_scope", "_pytest_asyncio_loop_scope"):
            lscope = getattr(obj, attr, None)
            if lscope is not None:
                return str(lscope)
    opt_val = getattr(getattr(cfg, "option", None), "asyncio_default_fixture_loop_scope", None)
    if opt_val:
        return str(opt_val)
    try:
        ini_val = cfg.getini("asyncio_default_fixture_loop_scope")
        if ini_val:
            return str(ini_val)
    except (ValueError, KeyError):
        pass
    return "function"


def _effective_pa_asyncio_mode(cfg: Any) -> str:
    opt_val = getattr(getattr(cfg, "option", None), "asyncio_mode", None)
    if opt_val:
        return str(opt_val).lower()
    try:
        ini_val = cfg.getini("asyncio_mode")
        if ini_val:
            return str(ini_val).lower()
    except (ValueError, KeyError):
        pass
    return "strict"


def _unwrap_pytest_asyncio_fixture(fd: Any, ffn: Any) -> tuple[Any, bool] | None:
    """Return `(raw_fx_fn, is_pytest_asyncio_wrapped)` or `None` if unsupported."""
    if _has_non_function_loop_scope(ffn) or _has_non_function_loop_scope(fd):
        return None
    if any(a in _PYTEST_ASYNCIO_NON_FN_RUNNERS for a in getattr(fd, "argnames", ())):
        return None
    wrapped = getattr(ffn, "__wrapped__", None)
    if wrapped is None:
        return (ffn, False)
    fmod = getattr(ffn, "__module__", "") or ""
    is_pa = (
        fmod.startswith("pytest_asyncio")
        or hasattr(ffn, "_pytest_asyncio_scope")
        or bool(getattr(ffn, "_is_pytest_asyncio_fixture", False))
        or hasattr(ffn, "loop_scope")
    )
    if not is_pa:
        return None
    if _has_non_function_loop_scope(wrapped):
        return None
    if getattr(wrapped, "__wrapped__", None) is not None:
        return None
    return (wrapped, True)


def _compile_direct_item_plan(
    it: Any,
    cfg: Any,
    cls_p: Any,
    mod_p: Any,
    fm: Any = None,
) -> tuple[
    bool,
    bool,
    bool,
    str,
    tuple[tuple[str, Any, Any, tuple[str, ...]], ...],
    tuple[tuple[str, str, Any, tuple[str, ...]], ...],
    tuple[str, ...],
    bool,
    Any,
    bool,
    bool,
] | None:
    """Compile a direct-call plan for a plain sync or function-scoped asyncio test with direct
    params, `tmp_path`, `monkeypatch`, `scope='function'` fixtures (sync/yield/async/async-yield,
    including `autouse=True` and `usefixtures`), and pure non-generator `scope='session'` fixtures.
    Returns `None` if standard protocol is required."""
    import unittest as _ut
    from _pytest.python import Function

    it_type = type(it)
    is_std_fn = it_type is Function
    is_pytest_asyncio_coro = (
        (not is_std_fn)
        and isinstance(it, Function)
        and it_type.__name__ == "Coroutine"
        and (it_type.__module__ or "").startswith("pytest_asyncio")
    )
    if not is_std_fn and not is_pytest_asyncio_coro:
        return None
    fn = getattr(it, "obj", None)
    if fn is None:
        return None
    raw_fn = fn.__func__ if inspect.ismethod(fn) else fn
    if not inspect.isfunction(raw_fn):
        return None
    if (
        inspect.isasyncgenfunction(fn)
        or inspect.isgeneratorfunction(fn)
        or inspect.isasyncgenfunction(raw_fn)
        or inspect.isgeneratorfunction(raw_fn)
        or hasattr(fn, "is_hypothesis_test")
        or hasattr(raw_fn, "is_hypothesis_test")
        or hasattr(fn, "is_hypothesis_strategy_function")
        or hasattr(raw_fn, "is_hypothesis_strategy_function")
        or hasattr(fn, "hypothesis_explicit_examples")
        or hasattr(raw_fn, "hypothesis_explicit_examples")
        or hasattr(fn, "_hypothesis_internal_use_seed")
        or hasattr(raw_fn, "_hypothesis_internal_use_seed")
        or hasattr(fn, "_hypothesis_internal_settings_applied")
        or hasattr(raw_fn, "_hypothesis_internal_settings_applied")
        or hasattr(fn, "_hypothesis_internal_use_reproduce_failure")
        or hasattr(raw_fn, "_hypothesis_internal_use_reproduce_failure")
        or getattr(fn, "patchings", None)
        or getattr(raw_fn, "patchings", None)
        or (raw_fn.__code__.co_flags & (inspect.CO_VARARGS | inspect.CO_VARKEYWORDS))
    ):
        return None
    is_async_fn = inspect.iscoroutinefunction(fn) or inspect.iscoroutinefunction(raw_fn)
    if is_async_fn:
        if is_pytest_asyncio_coro:
            if getattr(it, "_loop_scope", None) != "function":
                return None
            lf_hook = getattr(cfg.hook, "pytest_asyncio_loop_factories", None)
            if lf_hook is not None and lf_hook.get_hookimpls():
                return None
            if it.get_closest_marker("trio") is not None or it.get_closest_marker("anyio") is not None:
                return None
        else:
            if it.get_closest_marker("anyio") is None or it.get_closest_marker("asyncio") is not None:
                return None
            cs_async = getattr(it, "callspec", None)
            if cs_async is None or "anyio_backend" not in cs_async.params:
                return None
            if not _is_plain_asyncio_backend(cs_async.params["anyio_backend"]):
                return None
    else:
        if is_pytest_asyncio_coro or it.get_closest_marker("asyncio") is not None:
            return None

    for m in it.iter_markers():
        if m.name in _BLOCKED_DIRECT_MARKERS:
            return None
    if cls_p is not None:
        cobj = cls_p.obj
        if (isinstance(cobj, type) and issubclass(cobj, _ut.TestCase)) or any(
            hasattr(cobj, h) for h in _BLOCKED_CLS_HOOKS
        ):
            return None
    if mod_p is not None:
        mobj = mod_p.obj
        if any(hasattr(mobj, h) for h in _BLOCKED_MOD_HOOKS):
            return None

    fi = getattr(it, "_fixtureinfo", None)
    if fi is None:
        return None
    autouse_list = (
        list(fm._getautousenames(it))
        if (fm is not None and hasattr(fm, "_getautousenames"))
        else []
    )
    ordered_initial: list[str] = []
    seen_initial: set[str] = set()
    for fname in (*autouse_list, *fi.initialnames, *fi.argnames):
        if fname in seen_initial:
            continue
        seen_initial.add(fname)
        ordered_initial.append(fname)

    cs = getattr(it, "callspec", None)
    pkeys = set(cs.params.keys()) if cs else set()
    has_anyio_param = is_async_fn and (not is_pytest_asyncio_coro) and ("anyio_backend" in pkeys)
    anyio_backend_val = cs.params["anyio_backend"] if has_anyio_param else None
    name2fds = fi.name2fixturedefs
    if has_anyio_param and not _is_identity_anyio_backend_fixture(name2fds):
        return None
    has_tmp_factory = hasattr(cfg, "_tmp_path_factory")
    uses_tmp_path = False

    sess_autouse_steps: list[tuple[str, Any, Any, tuple[str, ...]]] = []
    sess_visited: set[str] = set()
    sess_visiting: set[str] = set()

    def _resolve_pure_session_fixture(k: str) -> bool:
        if k in sess_visited:
            return True
        if k in sess_visiting:
            return False
        fds = name2fds.get(k)
        if not fds:
            return False
        fd = fds[-1]
        if fd.scope != "session" or fd.params is not None or getattr(fd, "unittest", False):
            return False
        ffn = fd.func
        raw_ffn = ffn.__func__ if inspect.ismethod(ffn) else ffn
        if not inspect.isfunction(raw_ffn):
            return False
        if (getattr(raw_ffn, "__module__", "") or "").startswith("_pytest."):
            return False
        if getattr(ffn, "patchings", None) or getattr(raw_ffn, "patchings", None):
            return False
        unwrapped = inspect.unwrap(raw_ffn)
        if (
            inspect.isgeneratorfunction(ffn)
            or inspect.iscoroutinefunction(ffn)
            or inspect.isasyncgenfunction(ffn)
            or inspect.isgeneratorfunction(raw_ffn)
            or inspect.iscoroutinefunction(raw_ffn)
            or inspect.isasyncgenfunction(raw_ffn)
            or inspect.isgeneratorfunction(unwrapped)
            or inspect.iscoroutinefunction(unwrapped)
            or inspect.isasyncgenfunction(unwrapped)
        ):
            return False
        fcode = raw_ffn.__code__
        if (fcode.co_flags & (inspect.CO_VARARGS | inspect.CO_VARKEYWORDS)) or fcode.co_kwonlyargcount != 0:
            return False
        fd_argnames = tuple(fd.argnames)
        if "request" in fd_argnames or k in fd_argnames:
            return False
        exp_args = len(fd_argnames) + (1 if inspect.ismethod(ffn) else 0)
        if fcode.co_argcount != exp_args:
            return False
        if (not inspect.ismethod(ffn)) and fcode.co_argcount > 0 and fcode.co_varnames[0] == "self":
            return False
        sess_visiting.add(k)
        for dep in fd_argnames:
            if not _resolve_pure_session_fixture(dep):
                sess_visiting.discard(k)
                return False
        sess_visiting.discard(k)
        sess_visited.add(k)
        sess_autouse_steps.append((k, fd, ffn, fd_argnames))
        return True

    topo_steps: list[tuple[str, str, Any, tuple[str, ...]]] = []
    visited: set[str] = set()
    in_progress: set[str] = set()

    def _resolve(k: str) -> bool:
        nonlocal uses_tmp_path
        if k in visited or k in sess_visited:
            return True
        if k in in_progress:
            return False
        if k == "anyio_backend" and has_anyio_param:
            visited.add(k)
            return True
        fds = name2fds.get(k)
        if not fds:
            return False
        fd = fds[-1]
        ffn = fd.func
        if k in pkeys:
            if ffn.__name__ == "get_direct_param_fixture_func" and fd.params is None:
                visited.add(k)
                return True
            return False
        if k == "tmp_path":
            if (
                (getattr(ffn, "__module__", "") or "") == "_pytest.tmpdir"
                and ffn.__name__ == "tmp_path"
                and fd.params is None
                and has_tmp_factory
            ):
                uses_tmp_path = True
                visited.add(k)
                return True
            return False
        if k == "monkeypatch":
            if (
                fd.params is None
                and fd.scope == "function"
                and (getattr(ffn, "__module__", "") or "") == "_pytest.monkeypatch"
            ):
                topo_steps.append(("monkeypatch", "monkeypatch", None, ()))
                visited.add(k)
                return True
        if k == "request":
            return False
        if fd.scope == "session":
            return _resolve_pure_session_fixture(k)
        if fd.scope != "function" or fd.params is not None:
            return False
        if getattr(fd, "unittest", False):
            return False
        if getattr(ffn, "__name__", "") == "get_direct_param_fixture_func":
            return False
        if getattr(ffn, "patchings", None):
            return False
        unwrapped_pair = _unwrap_pytest_asyncio_fixture(fd, ffn)
        if unwrapped_pair is None:
            return False
        raw_fx_fn, is_pa_wrapped = unwrapped_pair
        if not inspect.isfunction(raw_fx_fn):
            return False
        fmod = getattr(ffn, "__module__", "") or ""
        raw_fmod = getattr(raw_fx_fn, "__module__", "") or ""
        if raw_fmod.startswith("_pytest.") or ((not is_pa_wrapped) and fmod.startswith("_pytest.")):
            return False
        if getattr(raw_fx_fn, "patchings", None):
            return False
        if inspect.isgeneratorfunction(raw_fx_fn):
            fx_kind = "sync_gen"
        elif inspect.iscoroutinefunction(raw_fx_fn):
            if not is_async_fn:
                return False
            fx_kind = "async_val"
        elif inspect.isasyncgenfunction(raw_fx_fn):
            if not is_async_fn:
                return False
            fx_kind = "async_gen"
        else:
            fx_kind = "sync_val"
        if fx_kind in ("async_val", "async_gen"):
            is_pa_fixture = is_pa_wrapped or any(
                bool(getattr(o, "_is_pytest_asyncio_fixture", False))
                or hasattr(o, "_pytest_asyncio_scope")
                or hasattr(o, "_loop_scope")
                for o in (ffn, raw_fx_fn, fd)
            )
            if is_pytest_asyncio_coro:
                if not is_pa_fixture and _effective_pa_asyncio_mode(cfg) != "auto":
                    return False
                if _effective_pa_fixture_loop_scope(cfg, fd, ffn, raw_fx_fn) != "function":
                    return False
            elif is_pa_fixture:
                return False
        try:
            sig = inspect.signature(raw_fx_fn)
        except (TypeError, ValueError):
            return False
        if "request" in sig.parameters or "self" in sig.parameters or k in sig.parameters:
            return False
        f_deps: list[str] = []
        for p_name, param in sig.parameters.items():
            if param.kind in (
                inspect.Parameter.VAR_POSITIONAL,
                inspect.Parameter.VAR_KEYWORD,
                inspect.Parameter.POSITIONAL_ONLY,
            ):
                return False
            if param.default is not inspect.Parameter.empty:
                if p_name in name2fds:
                    return False
                continue
            f_deps.append(p_name)
        fd_argnames = tuple(fd.argnames)
        if is_pa_wrapped:
            filtered_fd_args = [a for a in fd_argnames if a not in _PYTEST_ASYNCIO_FN_RUNNERS]
            if filtered_fd_args != f_deps:
                return False
        else:
            if tuple(f_deps) != fd_argnames:
                return False
        in_progress.add(k)
        for dep in f_deps:
            if not _resolve(dep):
                in_progress.discard(k)
                return False
        in_progress.discard(k)
        visited.add(k)
        topo_steps.append((k, fx_kind, raw_fx_fn, tuple(f_deps)))
        return True

    # Resolve autouse, usefixtures, and explicit test parameters in pytest order.
    for fname in ordered_initial:
        if fname in _BUILTIN_AUTOUSE_OK:
            continue
        if fname == "anyio_backend" and has_anyio_param:
            visited.add("anyio_backend")
            continue
        fds = name2fds.get(fname)
        if not fds:
            return None
        fd0 = fds[-1]
        if fd0.scope == "session" and fname not in pkeys:
            if not _resolve_pure_session_fixture(fname):
                return None
        elif not _resolve(fname):
            return None

    if is_async_fn:
        async_step_names: set[str] = set()
        sync_prefix: list[tuple[str, str, Any, tuple[str, ...]]] = []
        async_suffix: list[tuple[str, str, Any, tuple[str, ...]]] = []
        for step in topo_steps:
            st_name, st_kind, _st_fn, st_deps = step
            if st_kind in ("async_val", "async_gen"):
                async_step_names.add(st_name)
                async_suffix.append(step)
            elif any(d in async_step_names for d in st_deps):
                return None
            else:
                sync_prefix.append(step)
        topo_steps = [*sync_prefix, *async_suffix]

    sanitized_prefix = re.sub(r"[\W]", "_", it.name)[:30]
    has_item_filterwarnings = it.get_closest_marker("filterwarnings") is not None
    has_teardown_or_mp = any(
        kind in ("sync_gen", "async_gen", "monkeypatch") for _, kind, _, _ in topo_steps
    )
    batch_async_safe = bool(
        is_async_fn
        and not is_pytest_asyncio_coro
        and not has_item_filterwarnings
        and not has_teardown_or_mp
    )
    return (
        is_async_fn,
        is_pytest_asyncio_coro,
        uses_tmp_path,
        sanitized_prefix,
        tuple(sess_autouse_steps),
        tuple(topo_steps),
        tuple(fi.argnames),
        has_anyio_param,
        anyio_backend_val,
        has_item_filterwarnings,
        batch_async_safe,
    )


_PYTEST_DIRECT_COMPAT_WARNED = False


def _check_pytest_direct_compat(cfg: Any = None, sess: Any = None) -> bool:
    """Validate `_pytest` internal attributes required by the direct-call fast path."""
    global _PYTEST_DIRECT_COMPAT_WARNED
    missing: list[str] = []
    try:
        import _pytest.config as _pc
        if not callable(getattr(_pc, "_prepareconfig", None)):
            missing.append("_pytest.config._prepareconfig")
    except Exception:
        missing.append("_pytest.config._prepareconfig")
    try:
        import _pytest.python as _pp
        im_cls = getattr(_pp, "IdMaker", None)
        if im_cls is None or not hasattr(im_cls, "make_unique_parameterset_ids"):
            missing.append("_pytest.python.IdMaker")
    except Exception:
        missing.append("_pytest.python.IdMaker")
    try:
        import _pytest.fixtures as _pf
        fd_cls = getattr(_pf, "FixtureDef", None)
        if fd_cls is None:
            missing.append("_pytest.fixtures.FixtureDef.cached_result")
        else:
            init_code = getattr(getattr(fd_cls, "__init__", None), "__code__", None)
            has_cr = hasattr(fd_cls, "cached_result") or (
                init_code is not None and "cached_result" in getattr(init_code, "co_names", ())
            )
            if not has_cr:
                missing.append("FixtureDef.cached_result")
    except Exception:
        missing.append("FixtureDef.cached_result")
    if cfg is not None:
        if cfg.pluginmanager.hasplugin("tmpdir") and not hasattr(cfg, "_tmp_path_factory"):
            missing.append("config._tmp_path_factory")
    if sess is not None:
        ss = getattr(sess, "_setupstate", None)
        if ss is None or not hasattr(ss, "teardown_exact") or not hasattr(ss, "stack"):
            missing.append("session._setupstate")
    if missing:
        if not _PYTEST_DIRECT_COMPAT_WARNED:
            _PYTEST_DIRECT_COMPAT_WARNED = True
            try:
                err_stream = sys.__stderr__ if sys.__stderr__ is not None else sys.stderr
                err_stream.write(
                    f"ryjin: pytest internal compatibility guard triggered (missing {', '.join(missing)}); "
                    "falling back to standard pytest protocol\n"
                )
                err_stream.flush()
            except Exception:
                pass
        return False
    return True


def _warn_if_return_not_none(res: Any, nodeid: str) -> None:
    if res is None:
        return
    import pytest as _pt
    warn_cls = getattr(_pt, "PytestReturnNotNoneWarning", UserWarning)
    warnings.warn(
        warn_cls(
            f"Expected None, but {nodeid} returned {res!r}, which will be an error in a future "
            "version of pytest. Did you mean to use `assert` instead of `return`?"
        )
    )


def _parse_timeout_seconds(raw: Any) -> float | None:
    if raw is None or raw is False:
        return None
    text = str(raw).strip()
    if not text:
        return None
    try:
        val = float(text)
    except ValueError:
        return None
    return val if val > 0.0 else None


def _resolve_item_timeout(it: Any, cfg: Any) -> tuple[float | None, str, bool]:
    """Resolve effective per-test timeout: `@pytest.mark.timeout(N)` > CLI `--timeout` > env > ini."""
    mk = it.get_closest_marker("timeout") if it is not None and hasattr(it, "get_closest_marker") else None
    raw_t: Any = None
    raw_m: Any = None
    raw_fo: Any = None
    has_marker_timeout = False
    if mk is not None:
        if "timeout" in mk.kwargs:
            raw_t = mk.kwargs["timeout"]
            has_marker_timeout = True
        elif mk.args:
            raw_t = mk.args[0]
            has_marker_timeout = True
        if "method" in mk.kwargs:
            raw_m = mk.kwargs["method"]
        elif len(mk.args) >= 2:
            raw_m = mk.args[1]
        if "func_only" in mk.kwargs:
            raw_fo = mk.kwargs["func_only"]
        elif len(mk.args) >= 3:
            raw_fo = mk.args[2]

    if has_marker_timeout:
        sec = _parse_timeout_seconds(raw_t)
    else:
        opt = getattr(cfg, "option", None)
        cli_t = getattr(opt, "timeout", None)
        if cli_t is not None and str(cli_t).strip() != "":
            sec = _parse_timeout_seconds(cli_t)
        elif os.environ.get("PYTEST_TIMEOUT"):
            sec = _parse_timeout_seconds(os.environ.get("PYTEST_TIMEOUT"))
        else:
            ini_t = None
            if cfg is not None and hasattr(cfg, "getini"):
                try:
                    ini_t = cfg.getini("timeout")
                except (ValueError, KeyError):
                    ini_t = None
            sec = _parse_timeout_seconds(ini_t)

    if sec is None:
        return (None, "signal", False)

    opt = getattr(cfg, "option", None)
    if raw_m is None:
        raw_m = getattr(opt, "timeout_method", None) or os.environ.get("PYTEST_TIMEOUT_METHOD")
        if raw_m is None and cfg is not None and hasattr(cfg, "getini"):
            try:
                raw_m = cfg.getini("timeout_method")
            except (ValueError, KeyError):
                raw_m = None
    method = str(raw_m).strip().lower() if raw_m else ("signal" if hasattr(signal, "setitimer") else "thread")

    if raw_fo is None:
        opt_fo = getattr(opt, "timeout_func_only", None)
        if opt_fo is not None:
            raw_fo = opt_fo
        elif os.environ.get("PYTEST_TIMEOUT_FUNC_ONLY"):
            raw_fo = os.environ.get("PYTEST_TIMEOUT_FUNC_ONLY")
        elif cfg is not None and hasattr(cfg, "getini"):
            try:
                raw_fo = cfg.getini("timeout_func_only")
            except (ValueError, KeyError):
                raw_fo = False
    func_only = _parse_ini_bool(raw_fo) if raw_fo is not None else False
    return (sec, method, func_only)


_TIMEOUT_RUNNER_TLS = threading.local()
_THREAD_TIMEOUT_ABANDONED = False


def _can_use_signal_timeout(method: str = "signal") -> bool:
    return (
        method != "thread"
        and hasattr(signal, "setitimer")
        and hasattr(signal, "SIGALRM")
        and threading.current_thread() is threading.main_thread()
    )


class _PersistentTimeoutRunner:
    """Single reusable daemon thread per worker for thread timeouts that also interrupt blocking C calls."""

    def __init__(self) -> None:
        self._q: queue.SimpleQueue[
            tuple[Any, dict[str, Any], threading.Event, contextvars.Context, Any] | None
        ] = queue.SimpleQueue()
        self._tid: int | None = None
        self._retired = False
        self._thread = threading.Thread(target=self._loop, name="ryjin-timeout-runner", daemon=True)
        self._thread.start()

    def _loop(self) -> None:
        self._tid = threading.get_ident()
        _TIMEOUT_RUNNER_TLS.in_runner = True
        while True:
            task = self._q.get()
            if task is None:
                return
            fn, box, done_ev, ctx, trace_fn = task
            if trace_fn is not None:
                sys.settrace(trace_fn)
            try:
                box["val"] = ctx.run(fn)
            except BaseException as exc:
                box["exc"] = exc
            finally:
                if trace_fn is not None:
                    sys.settrace(None)
                done_ev.set()
            if self._retired:
                return

    def run(
        self,
        fn: Any,
        timeout_sec: float,
        ctx: contextvars.Context | None = None,
        display_sec: float | None = None,
    ) -> Any:
        global _THREAD_TIMEOUT_ABANDONED
        shown = display_sec if display_sec is not None else timeout_sec
        done_ev = threading.Event()
        box: dict[str, Any] = {}
        eff_ctx = ctx if ctx is not None else contextvars.copy_context()
        trace_fn = sys.gettrace()
        self._q.put((fn, box, done_ev, eff_ctx, trace_fn))
        if done_ev.wait(timeout=timeout_sec):
            if "exc" in box:
                raise box["exc"]
            return box.get("val")
        # Caller returns immediately even if the runner thread is wedged inside a native call.
        self._retired = True
        _TIMEOUT_RUNNER_TLS.runner = None
        _THREAD_TIMEOUT_ABANDONED = True
        tid = self._tid
        if tid is not None:
            try:
                ctypes.pythonapi.PyThreadState_SetAsyncExc(
                    ctypes.c_ulong(tid),
                    ctypes.py_object(TimeoutError),
                )
            except Exception:
                pass
        self._q.put(None)
        raise TimeoutError(f"Failed: Timeout >{shown}s")


def _call_with_timeout(
    timeout_sec: float | None,
    method: str,
    fn: Any,
    ctx: contextvars.Context | None = None,
    display_sec: float | None = None,
) -> Any:
    if timeout_sec is None:
        return fn()
    shown = display_sec if display_sec is not None else timeout_sec
    if timeout_sec <= 0.0:
        if display_sec is not None and display_sec > 0.0:
            raise TimeoutError(f"Failed: Timeout >{shown}s")
        return fn()
    if _can_use_signal_timeout(method):
        def _on_alarm(_signum: int, _frame: Any) -> None:
            raise TimeoutError(f"Failed: Timeout >{shown}s")

        prev_handler = signal.getsignal(signal.SIGALRM)
        prev_timer = signal.getitimer(signal.ITIMER_REAL)
        signal.signal(signal.SIGALRM, _on_alarm)
        signal.setitimer(signal.ITIMER_REAL, timeout_sec)
        try:
            return fn()
        finally:
            signal.setitimer(signal.ITIMER_REAL, 0.0)
            signal.signal(signal.SIGALRM, prev_handler)
            if prev_timer[0] > 0.0:
                signal.setitimer(signal.ITIMER_REAL, prev_timer[0], prev_timer[1])
    if getattr(_TIMEOUT_RUNNER_TLS, "in_runner", False):
        return fn()
    runner = getattr(_TIMEOUT_RUNNER_TLS, "runner", None)
    if runner is None or runner._retired or not runner._thread.is_alive():
        runner = _PersistentTimeoutRunner()
        _TIMEOUT_RUNNER_TLS.runner = runner
    return runner.run(fn, timeout_sec, ctx=ctx, display_sec=shown)


@contextlib.contextmanager
def _item_timeout_guard(timeout_sec: float | None, method: str = "signal") -> Any:
    if timeout_sec is None or timeout_sec <= 0.0:
        yield
        return
    if _can_use_signal_timeout(method):
        def _on_alarm(_signum: int, _frame: Any) -> None:
            raise TimeoutError(f"Failed: Timeout >{timeout_sec}s")

        prev_handler = signal.getsignal(signal.SIGALRM)
        prev_timer = signal.getitimer(signal.ITIMER_REAL)
        signal.signal(signal.SIGALRM, _on_alarm)
        signal.setitimer(signal.ITIMER_REAL, timeout_sec)
        try:
            yield
        finally:
            signal.setitimer(signal.ITIMER_REAL, 0.0)
            signal.signal(signal.SIGALRM, prev_handler)
            if prev_timer[0] > 0.0:
                signal.setitimer(signal.ITIMER_REAL, prev_timer[0], prev_timer[1])
        return

    lock = threading.Lock()
    done = [False]
    tid = threading.get_ident()

    def _trigger_thread_timeout() -> None:
        with lock:
            if done[0]:
                return
            try:
                ctypes.pythonapi.PyThreadState_SetAsyncExc(
                    ctypes.c_ulong(tid),
                    ctypes.py_object(TimeoutError),
                )
            except Exception:
                pass

    timer = threading.Timer(timeout_sec, _trigger_thread_timeout)
    timer.daemon = True
    timer.start()
    try:
        yield
    finally:
        with lock:
            done[0] = True
        timer.cancel()


@contextlib.contextmanager
def _pytest8_warnings_context(ini_filters: Any, cmdline_filters: Any) -> Any:
    import warnings as _w
    from _pytest.config import apply_warning_filters

    with _w.catch_warnings():
        apply_warning_filters(ini_filters or (), cmdline_filters or ())
        yield


def _compile_base_warning_filters(cfg: Any) -> list[Any] | None:
    if (
        cfg is None
        or bool(getattr(sys.flags, "context_aware_warnings", 0))
        or not cfg.pluginmanager.hasplugin("warnings")
    ):
        return None
    import pytest as _pt
    from _pytest.config import apply_warning_filters

    pywarn = getattr(cfg.option, "pythonwarnings", None) or ()
    ini_warn = cfg.getini("filterwarnings") if hasattr(cfg, "getini") else ()
    with warnings.catch_warnings():
        if not sys.warnoptions:
            warnings.filterwarnings("always", category=DeprecationWarning)
            warnings.filterwarnings("always", category=PendingDeprecationWarning)
        removed_in_9 = getattr(_pt, "PytestRemovedIn9Warning", None)
        if removed_in_9 is not None:
            warnings.filterwarnings("error", category=removed_in_9)
        apply_warning_filters(ini_warn or (), pywarn or ())
        return list(warnings.filters)


@contextlib.contextmanager
def _fast_direct_warnings_context(
    cfg: Any,
    item: Any,
    base_warn_filters: list[Any] | None,
    has_item_filterwarnings: bool,
) -> Any:
    if (
        has_item_filterwarnings
        or base_warn_filters is None
        or bool(getattr(sys.flags, "context_aware_warnings", 0))
    ):
        if cfg is None or not cfg.pluginmanager.hasplugin("warnings"):
            yield
            return
        with _configured_warnings_context(cfg, item=item):
            yield
        return
    saved = warnings.filters[:]
    if saved != base_warn_filters:
        warnings.filters[:] = base_warn_filters
        warnings._filters_mutated()
    try:
        yield
    finally:
        if warnings.filters != saved:
            warnings.filters[:] = saved
            warnings._filters_mutated()


@contextlib.contextmanager
def _configured_warnings_context(cfg: Any, item: Any = None) -> Any:
    if cfg is None or not cfg.pluginmanager.hasplugin("warnings"):
        yield
        return
    import pytest as _pt
    from _pytest.config import apply_warning_filters, parse_warning_filter

    pywarn = getattr(cfg.option, "pythonwarnings", None) or ()
    ini_warn = cfg.getini("filterwarnings") if hasattr(cfg, "getini") else ()
    with warnings.catch_warnings():
        if not sys.warnoptions:
            warnings.filterwarnings("always", category=DeprecationWarning)
            warnings.filterwarnings("always", category=PendingDeprecationWarning)
        removed_in_9 = getattr(_pt, "PytestRemovedIn9Warning", None)
        if removed_in_9 is not None:
            warnings.filterwarnings("error", category=removed_in_9)
        apply_warning_filters(ini_warn or (), pywarn or ())
        if item is not None:
            for mark in item.iter_markers(name="filterwarnings"):
                for arg in mark.args:
                    warnings.filterwarnings(*parse_warning_filter(arg, escape=False))
        yield


def _junit_log_pass_enabled(cfg: Any, emit_test_cases: bool) -> bool:
    if not emit_test_cases or cfg is None or not hasattr(cfg, "getini"):
        return False
    try:
        return cfg.getini("junit_logging") in ("system-out", "system-err", "out-err", "all")
    except Exception:
        return False


def _reset_capture_bufs(
    devnull_out: io.StringIO | None,
    devnull_err: io.StringIO | None,
) -> None:
    if devnull_out is not None and devnull_out.tell():
        devnull_out.seek(0)
        devnull_out.truncate(0)
    if devnull_err is not None and devnull_err.tell():
        devnull_err.seek(0)
        devnull_err.truncate(0)


def _append_direct_test_case(
    test_cases_out: list[dict[str, Any]],
    node_id: str,
    file_rel: str,
    classname: str,
    name: str,
    outcome: str,
    dur_ms: float,
    fail_entry: dict[str, Any] | None = None,
    skip_msg: str = "",
    exc_short: str = "",
    devnull_out: io.StringIO | None = None,
    devnull_err: io.StringIO | None = None,
    junit_log_pass: bool = False,
) -> None:
    cap_out = ""
    cap_err = ""
    del junit_log_pass
    if devnull_out is not None and devnull_out.tell():
        cap_out = devnull_out.getvalue()
    if devnull_err is not None and devnull_err.tell():
        cap_err = devnull_err.getvalue()
    if outcome == "passed" and not cap_out and not cap_err:
        test_cases_out.append({
            "node_id": node_id,
            "file": file_rel,
            "classname": classname,
            "name": name,
            "status": "passed",
            "duration_ms": dur_ms,
        })
        return
    if outcome in ("failed", "setup_error", "error"):
        stage = fail_entry.get("stage") if fail_entry is not None else ("setup" if outcome == "setup_error" else "call")
        status = "error" if (outcome in ("setup_error", "error") or stage in ("setup", "teardown")) else "failed"
        longrepr_val = str(fail_entry.get("longrepr") or "") if fail_entry is not None else ""
        msg_raw = exc_short or _extract_short_failure_message(longrepr_val)
        msg_val = _scrub_secrets_in_text(msg_raw[:500]) if msg_raw else None
        trace_val = _scrub_secrets_in_text(longrepr_val) if longrepr_val else None
    elif outcome == "xfailed":
        status = "xfailed"
        msg_val = _scrub_secrets_in_text(skip_msg[:500]) if skip_msg else None
        trace_val = None
    elif outcome == "skipped":
        status = "skipped"
        msg_val = _scrub_secrets_in_text(skip_msg[:500]) if skip_msg else None
        trace_val = _scrub_secrets_in_text(skip_msg) if skip_msg else None
    else:
        status = "passed"
        msg_val = None
        trace_val = None
    tc: dict[str, Any] = {
        "node_id": node_id,
        "file": file_rel,
        "classname": classname,
        "name": name,
        "status": status,
        "duration_ms": dur_ms,
        "message": msg_val,
        "trace": trace_val,
    }
    if cap_out:
        tc["stdout"] = _scrub_secrets_in_text(cap_out)
    if cap_err:
        tc["stderr"] = _scrub_secrets_in_text(cap_err)
    test_cases_out.append(tc)


_LINUX_CPU_SAMPLE_STATE: list[Any] = [0.0, 0, 0, 0, 0]


def _sample_linux_cpu_eff_concurrency(requested_conc: int) -> int:
    """Throttle async multiplexing concurrency on Linux when host CPU utilization saturates."""
    if requested_conc <= 1 or not sys.platform.startswith("linux"):
        return max(1, requested_conc)
    now = time.monotonic()
    last_ts, last_busy, last_total, last_req, last_eff = _LINUX_CPU_SAMPLE_STATE
    if last_ts > 0.0 and (now - last_ts) < 0.05 and last_req == requested_conc and last_eff > 0:
        return last_eff
    try:
        with open("/proc/stat", "r", encoding="ascii") as f:
            first = f.readline()
    except OSError:
        return requested_conc
    if not first.startswith("cpu "):
        return requested_conc
    parts = first.split()
    if len(parts) < 8:
        return requested_conc
    try:
        vals = [int(x) for x in parts[1:9]]
    except ValueError:
        return requested_conc
    busy = vals[0] + vals[1] + vals[2] + vals[5] + vals[6] + (vals[7] if len(vals) > 7 else 0)
    total = busy + vals[3] + vals[4]
    eff = requested_conc
    if last_ts > 0.0 and total > last_total:
        delta_total = total - last_total
        delta_busy = max(0, busy - last_busy)
        busy_ratio = delta_busy / delta_total
        if busy_ratio > 0.95:
            eff = max(1, requested_conc // 4)
        elif busy_ratio > 0.90:
            eff = max(2, requested_conc // 2)
    _LINUX_CPU_SAMPLE_STATE[0] = now
    _LINUX_CPU_SAMPLE_STATE[1] = busy
    _LINUX_CPU_SAMPLE_STATE[2] = total
    _LINUX_CPU_SAMPLE_STATE[3] = requested_conc
    _LINUX_CPU_SAMPLE_STATE[4] = eff
    return eff


def _format_report_sections(report: Any, *, compact: bool = False) -> str:
    sections = getattr(report, "sections", None) or ()
    parts: list[str] = []
    for item in sections:
        if not isinstance(item, (tuple, list)) or len(item) != 2:
            continue
        secname, content = item
        if not content:
            continue
        text = str(content)
        if not text.endswith("\n"):
            text += "\n"
        parts.append(f"--- {secname} ---\n{text}")
    if not parts:
        return ""
    combined = "".join(parts)
    if compact and len(combined) > 2000:
        combined = "...(truncated)...\n" + combined[-2000:]
    return combined


class _DirectFdCapture:
    """Lightweight OS fd 1/2 capture for direct-call tests so child subprocess output appears on failure."""

    def __init__(self) -> None:
        self._out_f = tempfile.TemporaryFile(mode="w+b")
        self._err_f = tempfile.TemporaryFile(mode="w+b")
        self._out_fd = self._out_f.fileno()
        self._err_fd = self._err_f.fileno()
        self._saved_out: int | None = None
        self._saved_err: int | None = None
        self._active = False

    def enter(self) -> None:
        if self._active:
            return
        try:
            self._saved_out = os.dup(1)
            self._saved_err = os.dup(2)
            os.dup2(self._out_fd, 1)
            os.dup2(self._err_fd, 2)
            self._active = True
        except OSError:
            self.exit()

    def reset(self) -> None:
        for fd in (self._out_fd, self._err_fd):
            try:
                if os.lseek(fd, 0, os.SEEK_CUR) != 0 or os.fstat(fd).st_size != 0:
                    os.lseek(fd, 0, os.SEEK_SET)
                    os.ftruncate(fd, 0)
            except OSError:
                pass

    def read(self) -> tuple[str, str]:
        limit = 1024 * 1024
        marker = "... (earlier output truncated) ...\n"
        out_txt = ""
        err_txt = ""
        try:
            size = os.fstat(self._out_fd).st_size
            if size > 0:
                if size > limit:
                    os.lseek(self._out_fd, size - limit, os.SEEK_SET)
                    out_txt = marker + os.read(self._out_fd, limit).decode("utf-8", errors="replace")
                else:
                    os.lseek(self._out_fd, 0, os.SEEK_SET)
                    out_txt = os.read(self._out_fd, size).decode("utf-8", errors="replace")
        except OSError:
            pass
        try:
            size = os.fstat(self._err_fd).st_size
            if size > 0:
                if size > limit:
                    os.lseek(self._err_fd, size - limit, os.SEEK_SET)
                    err_txt = marker + os.read(self._err_fd, limit).decode("utf-8", errors="replace")
                else:
                    os.lseek(self._err_fd, 0, os.SEEK_SET)
                    err_txt = os.read(self._err_fd, size).decode("utf-8", errors="replace")
        except OSError:
            pass
        return out_txt, err_txt

    def exit(self) -> None:
        if self._saved_out is not None:
            try:
                os.dup2(self._saved_out, 1)
            except OSError:
                pass
            try:
                os.close(self._saved_out)
            except OSError:
                pass
            self._saved_out = None
        if self._saved_err is not None:
            try:
                os.dup2(self._saved_err, 2)
            except OSError:
                pass
            try:
                os.close(self._saved_err)
            except OSError:
                pass
            self._saved_err = None
        self._active = False

    def close(self) -> None:
        self.exit()
        for f in (self._out_f, self._err_f):
            try:
                f.close()
            except OSError:
                pass


def _make_direct_fd_capture(cfg: Any, *, in_subinterpreter: bool = False) -> _DirectFdCapture | None:
    if in_subinterpreter:
        return None
    try:
        cap_opt = str(cfg.getvalue("capture") or "fd")
    except Exception:
        cap_opt = "fd"
    if cap_opt in ("no", "tee-sys", "sys"):
        return None
    try:
        return _DirectFdCapture()
    except OSError:
        return None


def _run_direct_item(
    it: Any,
    direct_plan: tuple[Any, ...],
    cfg: Any,
    sess: Any,
    cls_p: Any,
    nxt: Any,
    s_direct: list[tuple[Any, tuple[str, ...]]],
    t_direct: list[tuple[Any, tuple[str, ...]]],
    root_real: str,
    llm: bool,
    llm_full_tb: bool,
    capture_locals: bool,
    t_it0: float,
    Skipped: Any,
    XFailed: Any,
    item_hit_project: list[bool] | None = None,
    async_runner_box: list[Any] | None = None,
    record_phase_fn: Any = None,
    base_warn_filters: list[Any] | None = None,
    test_cases_out: list[dict[str, Any]] | None = None,
    devnull_out: io.StringIO | None = None,
    devnull_err: io.StringIO | None = None,
    junit_log_pass: bool = False,
    td_skip_sink: list[str] | None = None,
    fd_cap: _DirectFdCapture | None = None,
) -> tuple[str, list[dict[str, Any]]]:
    from _pytest.outcomes import Exit as _PytestExit

    _reset_capture_bufs(devnull_out, devnull_err)
    if fd_cap is not None:
        fd_cap.reset()
    if sess._setupstate.stack:
        sess._setupstate.teardown_exact(sess)
    if item_hit_project is not None:
        item_hit_project[0] = False
    (
        is_async_fn,
        is_pytest_asyncio_coro,
        uses_tmp_path,
        sanitized_prefix,
        sess_autouse_steps,
        topo_steps,
        item_argnames,
        has_anyio_param,
        anyio_backend_val,
        has_item_filterwarnings,
        _batch_async_safe,
    ) = direct_plan
    params = it.callspec.params if hasattr(it, "callspec") else {}
    env_vals = dict(params)
    if has_anyio_param:
        env_vals["anyio_backend"] = anyio_backend_val
    in_setup = True
    created_tmp = None
    call_outcome = "passed"
    fail_entries: list[dict[str, Any]] = []
    sync_steps = [st for st in topo_steps if st[1] not in ("async_val", "async_gen")]
    async_steps = [st for st in topo_steps if st[1] in ("async_val", "async_gen")]
    sync_finalizers: list[tuple[str, str, Any]] = []
    async_finalizers: list[tuple[str, str, Any]] = []
    td_excs: list[BaseException] = []
    td_skip_outcome = ""
    td_skip_msg = ""
    direct_skip_msg = ""
    direct_exc_short = ""
    t_setup0 = t_it0
    t_call0: float | None = None
    t_call_end: float | None = None
    t_td0: float | None = None
    t_sec, t_method, t_func_only = _resolve_item_timeout(it, cfg)
    use_thread_timeout = t_sec is not None and t_sec > 0.0 and not _can_use_signal_timeout(t_method)
    outer_timeout_ctx = (
        contextlib.nullcontext()
        if (use_thread_timeout or t_func_only or t_sec is None)
        else _item_timeout_guard(t_sec, t_method)
    )
    call_timeout_ctx = (
        contextlib.nullcontext()
        if (use_thread_timeout or not t_func_only or t_sec is None)
        else _item_timeout_guard(t_sec, t_method)
    )
    td_deadline = (time.monotonic() + t_sec) if (use_thread_timeout and not t_func_only and t_sec is not None) else None
    thread_to_ctx = contextvars.copy_context() if (use_thread_timeout and not t_func_only) else None

    def _make_direct_fail_entry(exc: BaseException, stage: str, t_now: float) -> dict[str, Any]:
        tb = exc.__traceback__
        extra_secrets = _collect_tb_secret_values(tb, root_real)
        msg = (
            _format_llm_traceback(type(exc), exc, tb, root_real)
            if (llm and not llm_full_tb)
            else "".join(traceback.format_exception(type(exc), exc, tb))
        )
        if stage == "setup":
            msg = f"error_setup: {msg}"
        elif stage == "teardown":
            msg = f"error_teardown: {msg}"
        if devnull_out is not None:
            devnull_out.flush()
        if devnull_err is not None:
            devnull_err.flush()
        cap_out = devnull_out.getvalue() if devnull_out is not None else ""
        cap_err = devnull_err.getvalue() if devnull_err is not None else ""
        if fd_cap is not None:
            fd_out, fd_err = fd_cap.read()
            if fd_out:
                cap_out += fd_out
            if fd_err:
                cap_err += fd_err
        sec_items: list[tuple[str, str]] = []
        if cap_out:
            sec_items.append((f"Captured stdout {stage}", cap_out))
        if cap_err:
            sec_items.append((f"Captured stderr {stage}", cap_err))
        if sec_items:
            sec_txt = _format_report_sections(
                types.SimpleNamespace(sections=sec_items),
                compact=(llm and not llm_full_tb),
            )
            if sec_txt:
                msg = f"{msg.rstrip()}\n{sec_txt.rstrip()}"
        fe: dict[str, Any] = {
            "node_id": it.nodeid,
            "duration_ms": round((t_now - t_it0) * 1000.0, 2),
            "stage": stage,
            "exc_type": type(exc).__name__,
            "hit_project_code": bool((item_hit_project and item_hit_project[0]) or _tb_hits_project_code(tb, root_real)),
            "longrepr": msg,
        }
        if _is_first_party_missing_symbol(type(exc), exc, msg, root_real):
            fe["first_party_missing_symbol"] = True
        if capture_locals:
            fe["locals"] = _extract_tb_locals(tb, root_real, secret_sink=extra_secrets)
        _scrub_failure_entry(fe, extra_secrets)
        return fe

    def _run_common_setup() -> None:
        nonlocal created_tmp
        for sfn, sargs in s_direct:
            sfn(item=it) if "item" in sargs else sfn()
        for s_name, s_fd, s_fn, s_deps in sess_autouse_steps:
            cached = getattr(s_fd, "cached_result", None)
            if cached is not None:
                if len(cached) >= 3 and cached[2] is not None:
                    exc_info = cached[2]
                    if isinstance(exc_info, tuple) and len(exc_info) == 2:
                        exc_obj, exc_tb = exc_info
                        raise exc_obj.with_traceback(exc_tb) if exc_tb is not None else exc_obj
                    raise exc_info
                env_vals[s_name] = cached[0]
            else:
                try:
                    s_val = s_fn(*(env_vals[d] for d in s_deps))
                except BaseException as s_exc:
                    s_fd.cached_result = (None, None, (s_exc, s_exc.__traceback__))
                    raise
                s_fd.cached_result = (s_val, None, None)
                env_vals[s_name] = s_val
        if uses_tmp_path:
            created_tmp = cfg._tmp_path_factory.mktemp(sanitized_prefix, numbered=True)
            env_vals["tmp_path"] = created_tmp

    def _run_t_direct_hooks() -> None:
        for tfn, targs in t_direct:
            kw = {}
            if "item" in targs:
                kw["item"] = it
            if "nextitem" in targs:
                kw["nextitem"] = nxt
            tfn(**kw) if kw else tfn()

    def _run_sync_prefix_setup() -> None:
        _run_common_setup()
        for fx_name, fx_kind, fx_fn, fx_deps in sync_steps:
            if fx_kind == "monkeypatch":
                from _pytest.monkeypatch import MonkeyPatch
                mp = MonkeyPatch()
                env_vals["monkeypatch"] = mp
                sync_finalizers.append(("monkeypatch", "monkeypatch", mp))
            elif fx_kind == "sync_gen":
                fkw = {d: env_vals[d] for d in fx_deps}
                gen = fx_fn(**fkw)
                try:
                    val = next(gen)
                except StopIteration:
                    raise ValueError(f"{fx_name} did not yield a value")
                env_vals[fx_name] = val
                sync_finalizers.append(("sync_gen", fx_name, gen))
            else:
                fkw = {d: env_vals[d] for d in fx_deps}
                env_vals[fx_name] = fx_fn(**fkw)

    def _unwind_sync_finalizers() -> None:
        nonlocal td_skip_outcome, td_skip_msg
        for fin_kind, fin_name, fin_obj in reversed(sync_finalizers):
            try:
                if fin_kind == "monkeypatch":
                    fin_obj.undo()
                elif fin_kind == "sync_gen":
                    try:
                        next(fin_obj)
                    except StopIteration:
                        pass
                    else:
                        try:
                            fin_obj.close()
                        except BaseException:
                            pass
                        import pytest as _pt
                        _pt.fail(
                            f"fixture function has more than one 'yield': {fin_name}",
                            pytrace=False,
                        )
            except Skipped as td_sk:
                if not td_skip_outcome:
                    td_skip_outcome = "skipped"
                    td_skip_msg = str(getattr(td_sk, "msg", None) or td_sk or "")
                if td_skip_sink is not None:
                    td_skip_sink.append("skipped")
            except XFailed as td_xf:
                if not td_skip_outcome:
                    td_skip_outcome = "xfailed"
                    td_skip_msg = str(getattr(td_xf, "msg", None) or td_xf or "").removeprefix("reason: ")
                if td_skip_sink is not None:
                    td_skip_sink.append("xfailed")
            except BaseException as td_e:
                if type(td_e) is KeyboardInterrupt or isinstance(td_e, _PytestExit):
                    raise
                td_excs.append(td_e)

    def _run_all_sync_teardown() -> None:
        _unwind_sync_finalizers()
        if t_direct:
            try:
                _run_t_direct_hooks()
            except BaseException as td_e:
                if type(td_e) is KeyboardInterrupt or isinstance(td_e, _PytestExit):
                    raise
                td_excs.append(td_e)

    def _do_sync_setup_and_call() -> None:
        nonlocal in_setup, t_call0, t_call_end
        _run_sync_prefix_setup()
        in_setup = False
        t_call0 = time.perf_counter()
        if record_phase_fn is not None:
            record_phase_fn(t_call0 - t_setup0, "setup", it.nodeid)
        call_kwargs = {a: env_vals[a] for a in item_argnames}
        target_fn = getattr(cls_p.obj(), it.originalname) if cls_p is not None else it.obj
        with call_timeout_ctx:
            if use_thread_timeout and t_func_only and t_sec is not None:
                res = _call_with_timeout(
                    t_sec,
                    t_method,
                    lambda: target_fn(**call_kwargs),
                    display_sec=t_sec,
                )
            else:
                res = target_fn(**call_kwargs)
        _warn_if_return_not_none(res, it.nodeid)
        t_call_end = time.perf_counter()
        if record_phase_fn is not None:
            record_phase_fn(t_call_end - t_call0, "call", it.nodeid)

    async def _drive_async_suffix_and_call() -> None:
        nonlocal in_setup, t_call0, t_call_end, t_td0
        nonlocal call_outcome, direct_skip_msg, direct_exc_short, td_skip_outcome, td_skip_msg
        try:
            for fx_name, fx_kind, fx_fn, fx_deps in async_steps:
                fkw = {d: env_vals[d] for d in fx_deps}
                if fx_kind == "async_gen":
                    agen = fx_fn(**fkw)
                    try:
                        val = await agen.__anext__()
                    except StopAsyncIteration:
                        raise ValueError(f"{fx_name} did not yield a value")
                    env_vals[fx_name] = val
                    async_finalizers.append(("async_gen", fx_name, agen))
                else:
                    env_vals[fx_name] = await fx_fn(**fkw)
            in_setup = False
            t_call0 = time.perf_counter()
            if record_phase_fn is not None:
                record_phase_fn(t_call0 - t_setup0, "setup", it.nodeid)
            call_kwargs = {a: env_vals[a] for a in item_argnames}
            target_fn = getattr(cls_p.obj(), it.originalname) if cls_p is not None else it.obj
            with call_timeout_ctx:
                res = await target_fn(**call_kwargs)
            if not has_anyio_param:
                _warn_if_return_not_none(res, it.nodeid)
            t_call_end = time.perf_counter()
            if record_phase_fn is not None:
                record_phase_fn(t_call_end - t_call0, "call", it.nodeid)
        except Skipped as sk_exc:
            call_outcome = "skipped"
            direct_skip_msg = str(getattr(sk_exc, "msg", None) or sk_exc or "")
            t_now = time.perf_counter()
            if record_phase_fn is not None:
                if t_call0 is None:
                    record_phase_fn(t_now - t_setup0, "setup", it.nodeid)
                else:
                    t_call_end = t_now
                    record_phase_fn(t_now - t_call0, "call", it.nodeid)
        except XFailed as xf_exc:
            call_outcome = "xfailed"
            direct_skip_msg = str(getattr(xf_exc, "msg", None) or xf_exc or "").removeprefix("reason: ")
            t_now = time.perf_counter()
            if record_phase_fn is not None:
                if t_call0 is None:
                    record_phase_fn(t_now - t_setup0, "setup", it.nodeid)
                else:
                    t_call_end = t_now
                    record_phase_fn(t_now - t_call0, "call", it.nodeid)
        except BaseException as exc:
            if type(exc) is KeyboardInterrupt or isinstance(exc, _PytestExit):
                raise
            call_outcome = "setup_error" if in_setup else "failed"
            direct_exc_short = f"{type(exc).__name__}: {exc}"
            t_now = time.perf_counter()
            if record_phase_fn is not None:
                if t_call0 is None:
                    record_phase_fn(t_now - t_setup0, "setup", it.nodeid)
                else:
                    t_call_end = t_now
                    record_phase_fn(t_now - t_call0, "call", it.nodeid)
            fail_entries.append(_make_direct_fail_entry(exc, "setup" if in_setup else "call", t_now))
        finally:
            if async_finalizers:
                t_td0 = time.perf_counter()
                for _fin_kind, fin_name, fin_obj in reversed(async_finalizers):
                    try:
                        try:
                            await fin_obj.__anext__()
                        except StopAsyncIteration:
                            pass
                        else:
                            try:
                                await fin_obj.aclose()
                            except BaseException:
                                pass
                            import pytest as _pt
                            _pt.fail(
                                f"fixture function has more than one 'yield': {fin_name}",
                                pytrace=False,
                            )
                    except Skipped as td_sk:
                        if not td_skip_outcome:
                            td_skip_outcome = "skipped"
                            td_skip_msg = str(getattr(td_sk, "msg", None) or td_sk or "")
                        if td_skip_sink is not None:
                            td_skip_sink.append("skipped")
                    except XFailed as td_xf:
                        if not td_skip_outcome:
                            td_skip_outcome = "xfailed"
                            td_skip_msg = str(getattr(td_xf, "msg", None) or td_xf or "").removeprefix("reason: ")
                        if td_skip_sink is not None:
                            td_skip_sink.append("xfailed")
                    except BaseException as td_e:
                        if type(td_e) is KeyboardInterrupt or isinstance(td_e, _PytestExit):
                            raise
                        td_excs.append(td_e)

    def _run_async_item_full() -> None:
        nonlocal async_runner_box, in_setup, t_call0, t_call_end, t_td0
        nonlocal call_outcome, direct_skip_msg, direct_exc_short
        item_ctx = thread_to_ctx if thread_to_ctx is not None else contextvars.Context()
        try:
            # Run synchronous fixtures outside any running event loop so asyncio.run() works.
            item_ctx.run(_run_sync_prefix_setup)
            if not async_steps and use_thread_timeout and t_func_only and t_sec is not None:
                in_setup = False
                t_call0 = time.perf_counter()
                if record_phase_fn is not None:
                    record_phase_fn(t_call0 - t_setup0, "setup", it.nodeid)
                call_kwargs = {a: env_vals[a] for a in item_argnames}
                target_fn = getattr(cls_p.obj(), it.originalname) if cls_p is not None else it.obj

                async def _await_call_only() -> Any:
                    return await target_fn(**call_kwargs)

                if is_pytest_asyncio_coro:
                    local_runner = asyncio.Runner()
                    local_runner.__enter__()
                    wedged = False
                    try:
                        res = _call_with_timeout(
                            t_sec,
                            t_method,
                            lambda: local_runner.run(_await_call_only(), context=item_ctx),
                            display_sec=t_sec,
                        )
                    except TimeoutError:
                        wedged = True
                        raise
                    finally:
                        if not wedged:
                            try:
                                _drain_runner_pending_tasks(local_runner, contextvars)
                            finally:
                                local_runner.__exit__(None, None, None)
                else:
                    if async_runner_box is None:
                        async_runner_box = [None]
                    runner = async_runner_box[0]
                    if runner is not None and runner.get_loop().is_closed():
                        try:
                            runner.__exit__(None, None, None)
                        except Exception:
                            pass
                        runner = None
                        async_runner_box[0] = None
                    if runner is None:
                        runner = asyncio.Runner()
                        runner.__enter__()
                        async_runner_box[0] = runner
                    wedged = False
                    try:
                        res = _call_with_timeout(
                            t_sec,
                            t_method,
                            lambda: runner.run(_await_call_only(), context=item_ctx),
                            display_sec=t_sec,
                        )
                    except TimeoutError:
                        wedged = True
                        async_runner_box[0] = None
                        raise
                    finally:
                        if not wedged:
                            _drain_runner_pending_tasks(runner, contextvars)
                            loop = runner.get_loop()
                            if (
                                loop.is_closed()
                                or loop.get_exception_handler() is not None
                                or loop.get_task_factory() is not None
                                or loop.get_debug()
                            ):
                                try:
                                    runner.__exit__(None, None, None)
                                except Exception:
                                    pass
                                async_runner_box[0] = None
                if not has_anyio_param:
                    _warn_if_return_not_none(res, it.nodeid)
                t_call_end = time.perf_counter()
                if record_phase_fn is not None:
                    record_phase_fn(t_call_end - t_call0, "call", it.nodeid)
            elif is_pytest_asyncio_coro:
                with asyncio.Runner() as local_runner:
                    try:
                        local_runner.run(_drive_async_suffix_and_call(), context=item_ctx)
                    finally:
                        _drain_runner_pending_tasks(local_runner, contextvars)
            else:
                if async_runner_box is None:
                    async_runner_box = [None]
                runner = async_runner_box[0]
                if runner is not None and runner.get_loop().is_closed():
                    try:
                        runner.__exit__(None, None, None)
                    except Exception:
                        pass
                    runner = None
                    async_runner_box[0] = None
                if runner is None:
                    runner = asyncio.Runner()
                    runner.__enter__()
                    async_runner_box[0] = runner
                try:
                    runner.run(_drive_async_suffix_and_call(), context=item_ctx)
                finally:
                    _drain_runner_pending_tasks(runner, contextvars)
                    loop = runner.get_loop()
                    if (
                        loop.is_closed()
                        or loop.get_exception_handler() is not None
                        or loop.get_task_factory() is not None
                        or loop.get_debug()
                    ):
                        try:
                            runner.__exit__(None, None, None)
                        except Exception:
                            pass
                        async_runner_box[0] = None
        except Skipped as sk_exc:
            call_outcome = "skipped"
            direct_skip_msg = str(getattr(sk_exc, "msg", None) or sk_exc or "")
            t_now = time.perf_counter()
            if record_phase_fn is not None:
                if t_call0 is None:
                    record_phase_fn(t_now - t_setup0, "setup", it.nodeid)
                else:
                    t_call_end = t_now
                    record_phase_fn(t_now - t_call0, "call", it.nodeid)
        except XFailed as xf_exc:
            call_outcome = "xfailed"
            direct_skip_msg = str(getattr(xf_exc, "msg", None) or xf_exc or "").removeprefix("reason: ")
            t_now = time.perf_counter()
            if record_phase_fn is not None:
                if t_call0 is None:
                    record_phase_fn(t_now - t_setup0, "setup", it.nodeid)
                else:
                    t_call_end = t_now
                    record_phase_fn(t_now - t_call0, "call", it.nodeid)
        except BaseException as exc:
            if type(exc) is KeyboardInterrupt or isinstance(exc, _PytestExit):
                raise
            if not fail_entries and call_outcome == "passed":
                call_outcome = "setup_error" if in_setup else "failed"
                direct_exc_short = f"{type(exc).__name__}: {exc}"
                t_now = time.perf_counter()
                if record_phase_fn is not None:
                    if t_call0 is None:
                        record_phase_fn(t_now - t_setup0, "setup", it.nodeid)
                    else:
                        t_call_end = t_now
                        record_phase_fn(t_now - t_call0, "call", it.nodeid)
                fail_entries.append(_make_direct_fail_entry(exc, "setup" if in_setup else "call", t_now))
        finally:
            if t_td0 is None:
                t_td0 = time.perf_counter()
            if sync_finalizers or t_direct:
                item_ctx.run(_run_all_sync_teardown)

    with _fast_direct_warnings_context(cfg, it, base_warn_filters, has_item_filterwarnings):
        if is_async_fn:
            try:
                with outer_timeout_ctx:
                    if use_thread_timeout and not t_func_only and t_sec is not None:
                        try:
                            _call_with_timeout(
                                t_sec,
                                t_method,
                                _run_async_item_full,
                                ctx=thread_to_ctx,
                                display_sec=t_sec,
                            )
                        except TimeoutError as exc:
                            if not fail_entries and call_outcome == "passed":
                                call_outcome = "setup_error" if in_setup else "failed"
                                direct_exc_short = f"{type(exc).__name__}: {exc}"
                                t_now = time.perf_counter()
                                fail_entries.append(_make_direct_fail_entry(exc, "setup" if in_setup else "call", t_now))
                            if sync_finalizers or t_direct:
                                if t_td0 is None:
                                    t_td0 = time.perf_counter()
                                try:
                                    _call_with_timeout(
                                        max(0.05, min(t_sec, 0.5)),
                                        t_method,
                                        _run_all_sync_teardown,
                                        ctx=thread_to_ctx,
                                        display_sec=t_sec,
                                    )
                                except TimeoutError:
                                    pass
                    else:
                        _run_async_item_full()
            except TimeoutError as td_to:
                td_excs.append(td_to)
            except BaseException as exc:
                if type(exc) is KeyboardInterrupt or isinstance(exc, _PytestExit):
                    raise
                if not fail_entries and call_outcome == "passed":
                    call_outcome = "setup_error" if in_setup else "failed"
                    direct_exc_short = f"{type(exc).__name__}: {exc}"
                    t_now = time.perf_counter()
                    fail_entries.append(_make_direct_fail_entry(exc, "setup" if in_setup else "call", t_now))
        else:
            setup_or_call_timed_out = False
            try:
                with outer_timeout_ctx:
                    try:
                        if use_thread_timeout and not t_func_only and t_sec is not None:
                            _call_with_timeout(
                                t_sec,
                                t_method,
                                _do_sync_setup_and_call,
                                ctx=thread_to_ctx,
                                display_sec=t_sec,
                            )
                        else:
                            _do_sync_setup_and_call()
                    except Skipped as sk_exc:
                        call_outcome = "skipped"
                        direct_skip_msg = str(getattr(sk_exc, "msg", None) or sk_exc or "")
                        t_now = time.perf_counter()
                        if record_phase_fn is not None:
                            if t_call0 is None:
                                record_phase_fn(t_now - t_setup0, "setup", it.nodeid)
                            else:
                                t_call_end = t_now
                                record_phase_fn(t_now - t_call0, "call", it.nodeid)
                    except XFailed as xf_exc:
                        call_outcome = "xfailed"
                        direct_skip_msg = str(getattr(xf_exc, "msg", None) or xf_exc or "").removeprefix("reason: ")
                        t_now = time.perf_counter()
                        if record_phase_fn is not None:
                            if t_call0 is None:
                                record_phase_fn(t_now - t_setup0, "setup", it.nodeid)
                            else:
                                t_call_end = t_now
                                record_phase_fn(t_now - t_call0, "call", it.nodeid)
                    except BaseException as exc:
                        if type(exc) is KeyboardInterrupt or isinstance(exc, _PytestExit):
                            raise
                        if isinstance(exc, TimeoutError):
                            setup_or_call_timed_out = True
                        call_outcome = "setup_error" if in_setup else "failed"
                        direct_exc_short = f"{type(exc).__name__}: {exc}"
                        t_now = time.perf_counter()
                        if record_phase_fn is not None:
                            if t_call0 is None:
                                record_phase_fn(t_now - t_setup0, "setup", it.nodeid)
                            else:
                                t_call_end = t_now
                                record_phase_fn(t_now - t_call0, "call", it.nodeid)
                        fail_entries.append(_make_direct_fail_entry(exc, "setup" if in_setup else "call", t_now))
                    finally:
                        t_td0 = time.perf_counter()
                        if sync_finalizers or t_direct:
                            if td_deadline is not None and t_sec is not None:
                                if setup_or_call_timed_out:
                                    try:
                                        _call_with_timeout(
                                            max(0.05, min(t_sec, 0.5)),
                                            t_method,
                                            _run_all_sync_teardown,
                                            ctx=thread_to_ctx,
                                            display_sec=t_sec,
                                        )
                                    except TimeoutError:
                                        pass
                                else:
                                    rem_td = td_deadline - time.monotonic()
                                    if rem_td <= 0.0:
                                        if not fail_entries:
                                            td_excs.append(TimeoutError(f"Failed: Timeout >{t_sec}s"))
                                        try:
                                            _call_with_timeout(
                                                0.05,
                                                t_method,
                                                _run_all_sync_teardown,
                                                ctx=thread_to_ctx,
                                                display_sec=t_sec,
                                            )
                                        except TimeoutError:
                                            pass
                                    else:
                                        try:
                                            _call_with_timeout(
                                                rem_td,
                                                t_method,
                                                _run_all_sync_teardown,
                                                ctx=thread_to_ctx,
                                                display_sec=t_sec,
                                            )
                                        except TimeoutError as td_to:
                                            td_excs.append(td_to)
                            else:
                                _run_all_sync_teardown()
            except TimeoutError as td_to:
                td_excs.append(td_to)
            except BaseException as td_exc_outer:
                if type(td_exc_outer) is KeyboardInterrupt or isinstance(td_exc_outer, _PytestExit):
                    raise
                td_excs.append(td_exc_outer)

        if td_excs:
            td_exc = (
                td_excs[0]
                if len(td_excs) == 1
                else BaseExceptionGroup("errors during test teardown", td_excs)
            )
            if not direct_exc_short:
                direct_exc_short = f"{type(td_exc).__name__}: {td_exc}"
            fail_entries.append(_make_direct_fail_entry(td_exc, "teardown", time.perf_counter()))
        if (
            created_tmp is not None
            and not fail_entries
            and getattr(cfg._tmp_path_factory, "_retention_policy", "all") == "failed"
        ):
            shutil.rmtree(created_tmp, ignore_errors=True)
        if record_phase_fn is not None and t_td0 is not None:
            record_phase_fn(time.perf_counter() - t_td0, "teardown", it.nodeid)

    if test_cases_out is not None:
        file_rel, classname, name = _split_nodeid_for_junit(it.nodeid, str(it.path), root_real)
        dur_ms = round((time.perf_counter() - t_it0) * 1000.0, 2)
        td_fe = next((fe for fe in fail_entries if fe.get("stage") == "teardown"), None)
        setup_fe = next((fe for fe in fail_entries if fe.get("stage") == "setup"), None)
        junit_fe = td_fe or setup_fe or (fail_entries[0] if fail_entries else None)
        if junit_fe is not None:
            junit_outcome = "failed"
        elif td_skip_outcome:
            junit_outcome = td_skip_outcome
        else:
            junit_outcome = call_outcome
        junit_exc_short = (
            f"{junit_fe.get('exc_type', '')}: {_extract_short_failure_message(str(junit_fe.get('longrepr') or ''))}"
            if (junit_fe is not None and td_fe is not None and call_outcome != "passed")
            else direct_exc_short
        )
        _append_direct_test_case(
            test_cases_out,
            it.nodeid,
            file_rel,
            classname,
            name,
            junit_outcome,
            dur_ms,
            fail_entry=junit_fe,
            skip_msg=(td_skip_msg or direct_skip_msg) if junit_fe is None else direct_skip_msg,
            exc_short=junit_exc_short,
            devnull_out=devnull_out,
            devnull_err=devnull_err,
            junit_log_pass=junit_log_pass,
        )
        _reset_capture_bufs(devnull_out, devnull_err)
    return call_outcome, fail_entries


def _run_direct_async_batch(
    batch_indices: list[int],
    rel_it: str,
    all_items: list[Any],
    direct_plans: list[Any],
    cfg: Any,
    sess: Any,
    root_real: str,
    llm: bool,
    llm_full_tb: bool,
    capture_locals: bool,
    Skipped: Any,
    XFailed: Any,
    async_io_concurrency: int,
    async_runner_box: list[Any],
    counts: list[int],
    failures: list[dict[str, Any]],
    cleared_lastfailed: set[str],
    prev_lf_set: set[str],
    file_durations_ms: dict[str, float],
    prog_batcher: Any = None,
    record_phase_fn: Any = None,
    base_warn_filters: list[Any] | None = None,
    item_hit_project: list[bool] | None = None,
    record_final_failure_fn: Any = None,
) -> None:
    """Multiplex a contiguous slice of hermetic direct async tests on one event loop."""
    from _pytest.outcomes import Exit as _PytestExit
    from _pytest.python import Class

    if sess._setupstate.stack:
        sess._setupstate.teardown_exact(sess)
    if item_hit_project is not None:
        item_hit_project[0] = False

    n_slots = len(batch_indices)
    # Run uninitialized pure session autouse fixtures synchronously once before launching tasks.
    sess_env: dict[str, Any] = {}
    for idx in batch_indices:
        dp = direct_plans[idx]
        for s_name, s_fd, s_fn, s_deps in dp[4]:
            cached = getattr(s_fd, "cached_result", None)
            if cached is not None:
                if not (len(cached) >= 3 and cached[2] is not None):
                    sess_env[s_name] = cached[0]
            else:
                try:
                    s_val = s_fn(*(sess_env[d] for d in s_deps))
                except BaseException as s_exc:
                    s_fd.cached_result = (None, None, (s_exc, s_exc.__traceback__))
                else:
                    s_fd.cached_result = (s_val, None, None)
                    sess_env[s_name] = s_val

    # Pre-create tmp_path directories in deterministic item order.
    created_tmps: list[Any] = [None] * n_slots
    for slot, idx in enumerate(batch_indices):
        dp = direct_plans[idx]
        if dp[2]:
            created_tmps[slot] = cfg._tmp_path_factory.mktemp(dp[3], numbered=True)

    runner = async_runner_box[0]
    if runner is not None and runner.get_loop().is_closed():
        try:
            runner.__exit__(None, None, None)
        except Exception:
            pass
        runner = None
        async_runner_box[0] = None
    if runner is None:
        runner = asyncio.Runner()
        runner.__enter__()
        async_runner_box[0] = runner

    eff_conc = _sample_linux_cpu_eff_concurrency(async_io_concurrency)
    slot_results: list[tuple[str, dict[str, Any] | None, float | None, float | None, float]] = [
        ("passed", None, None, None, 0.0)
    ] * n_slots
    ctx_aware_warn = bool(getattr(sys.flags, "context_aware_warnings", 0))
    slot_hits: list[list[bool]] = [[False] for _ in range(n_slots)]
    slot_ctxs: list[contextvars.Context] = [contextvars.Context() for _ in range(n_slots)]
    slot_envs: list[dict[str, Any]] = [{} for _ in range(n_slots)]
    slot_t_s0: list[float] = [0.0] * n_slots
    slot_ready: list[bool] = [False] * n_slots

    def _make_batch_fail_entry(
        slot: int, exc: BaseException, stage: str, t_now: float
    ) -> dict[str, Any]:
        it = all_items[batch_indices[slot]]
        t_s0 = slot_t_s0[slot]
        tb = exc.__traceback__
        extra_secrets = _collect_tb_secret_values(tb, root_real)
        msg = (
            _format_llm_traceback(type(exc), exc, tb, root_real)
            if (llm and not llm_full_tb)
            else "".join(traceback.format_exception(type(exc), exc, tb))
        )
        if stage == "setup":
            msg = f"error_setup: {msg}"
        fail_entry: dict[str, Any] = {
            "node_id": it.nodeid,
            "duration_ms": round((t_now - t_s0) * 1000.0, 2),
            "stage": stage,
            "exc_type": type(exc).__name__,
            "hit_project_code": bool(slot_hits[slot][0] or _tb_hits_project_code(tb, root_real)),
            "longrepr": msg,
        }
        if _is_first_party_missing_symbol(type(exc), exc, msg, root_real):
            fail_entry["first_party_missing_symbol"] = True
        if capture_locals:
            fail_entry["locals"] = _extract_tb_locals(tb, root_real, secret_sink=extra_secrets)
        _scrub_failure_entry(fail_entry, extra_secrets)
        return fail_entry

    def _run_slot_sync_setup(slot: int) -> None:
        idx = batch_indices[slot]
        it = all_items[idx]
        dp = direct_plans[idx]
        (
            _is_async_fn,
            _is_pa_coro,
            uses_tmp_path,
            _sanitized_prefix,
            sess_autouse_steps,
            topo_steps,
            _item_argnames,
            has_anyio_param,
            anyio_backend_val,
            _has_item_fw,
            _batch_safe,
        ) = dp
        params = it.callspec.params if hasattr(it, "callspec") else {}
        env_vals = dict(params)
        if has_anyio_param:
            env_vals["anyio_backend"] = anyio_backend_val
        if uses_tmp_path:
            env_vals["tmp_path"] = created_tmps[slot]
        slot_envs[slot] = env_vals
        t_s0 = time.perf_counter()
        slot_t_s0[slot] = t_s0
        warn_cm = _configured_warnings_context(cfg, item=None) if ctx_aware_warn else contextlib.nullcontext()
        with warn_cm:
            try:
                for s_name, s_fd, _s_fn, _s_deps in sess_autouse_steps:
                    cached = getattr(s_fd, "cached_result", None)
                    if cached is not None:
                        if len(cached) >= 3 and cached[2] is not None:
                            exc_info = cached[2]
                            if isinstance(exc_info, tuple) and len(exc_info) == 2:
                                exc_obj, exc_tb = exc_info
                                raise exc_obj.with_traceback(exc_tb) if exc_tb is not None else exc_obj
                            raise exc_info
                        env_vals[s_name] = cached[0]
                for fx_name, fx_kind, fx_fn, fx_deps in topo_steps:
                    if fx_kind != "async_val":
                        fkw = {d: env_vals[d] for d in fx_deps}
                        env_vals[fx_name] = fx_fn(**fkw)
                slot_ready[slot] = True
            except Skipped:
                t_now = time.perf_counter()
                slot_results[slot] = ("skipped", None, t_now - t_s0, None, (t_now - t_s0) * 1000.0)
            except XFailed:
                t_now = time.perf_counter()
                slot_results[slot] = ("xfailed", None, t_now - t_s0, None, (t_now - t_s0) * 1000.0)
            except BaseException as exc:
                if type(exc) is KeyboardInterrupt or isinstance(exc, _PytestExit):
                    raise
                t_now = time.perf_counter()
                fail_entry = _make_batch_fail_entry(slot, exc, "setup", t_now)
                slot_results[slot] = ("setup_error", fail_entry, t_now - t_s0, None, (t_now - t_s0) * 1000.0)

    for slot in range(n_slots):
        slot_ctxs[slot].run(_ACTIVE_SLOT_HIT_CV.set, slot_hits[slot])
        slot_ctxs[slot].run(_run_slot_sync_setup, slot)

    async def _drive_batch() -> None:
        loop = asyncio.get_running_loop()
        sem = asyncio.Semaphore(max(1, eff_conc))

        async def _slot_coro(slot: int) -> None:
            idx = batch_indices[slot]
            it = all_items[idx]
            dp = direct_plans[idx]
            (
                _is_async_fn,
                _is_pa_coro,
                _uses_tmp_path,
                _sanitized_prefix,
                _sess_autouse_steps,
                topo_steps,
                item_argnames,
                has_anyio_param,
                _anyio_backend_val,
                _has_item_fw,
                _batch_safe,
            ) = dp
            cls_p = it.getparent(Class)
            env_vals = slot_envs[slot]
            in_setup = True
            outcome = "passed"
            fail_entry: dict[str, Any] | None = None
            setup_dur_s: float | None = None
            call_dur_s: float | None = None
            t_c0: float | None = None
            t_s0 = slot_t_s0[slot]
            warn_cm = _configured_warnings_context(cfg, item=None) if ctx_aware_warn else contextlib.nullcontext()
            try:
                async with sem:
                    with warn_cm:
                        for fx_name, fx_kind, fx_fn, fx_deps in topo_steps:
                            if fx_kind == "async_val":
                                fkw = {d: env_vals[d] for d in fx_deps}
                                env_vals[fx_name] = await fx_fn(**fkw)
                        in_setup = False
                        t_c0 = time.perf_counter()
                        setup_dur_s = t_c0 - t_s0
                        call_kwargs = {a: env_vals[a] for a in item_argnames}
                        target_fn = getattr(cls_p.obj(), it.originalname) if cls_p is not None else it.obj
                        res = await target_fn(**call_kwargs)
                        if not has_anyio_param:
                            _warn_if_return_not_none(res, it.nodeid)
                        call_dur_s = time.perf_counter() - t_c0
            except Skipped:
                outcome = "skipped"
                t_now = time.perf_counter()
                if t_c0 is None:
                    setup_dur_s = t_now - t_s0
                else:
                    call_dur_s = t_now - t_c0
            except XFailed:
                outcome = "xfailed"
                t_now = time.perf_counter()
                if t_c0 is None:
                    setup_dur_s = t_now - t_s0
                else:
                    call_dur_s = t_now - t_c0
            except BaseException as exc:
                if type(exc) is KeyboardInterrupt or isinstance(exc, _PytestExit):
                    raise
                outcome = "setup_error" if in_setup else "failed"
                t_now = time.perf_counter()
                if t_c0 is None:
                    setup_dur_s = t_now - t_s0
                else:
                    call_dur_s = t_now - t_c0
                fail_entry = _make_batch_fail_entry(slot, exc, "setup" if in_setup else "call", t_now)
            finally:
                if (
                    created_tmps[slot] is not None
                    and fail_entry is None
                    and getattr(cfg._tmp_path_factory, "_retention_policy", "all") == "failed"
                ):
                    shutil.rmtree(created_tmps[slot], ignore_errors=True)
            total_ms = (time.perf_counter() - t_s0) * 1000.0
            slot_results[slot] = (outcome, fail_entry, setup_dur_s, call_dur_s, total_ms)

        ready_slots = [slot for slot in range(n_slots) if slot_ready[slot]]
        tasks = [
            loop.create_task(_slot_coro(slot), context=slot_ctxs[slot])
            for slot in ready_slots
        ]
        if tasks:
            gather_results = await asyncio.gather(*tasks, return_exceptions=True)
            for slot, g_res in zip(ready_slots, gather_results):
                if isinstance(g_res, BaseException):
                    if type(g_res) is KeyboardInterrupt or isinstance(g_res, _PytestExit):
                        raise g_res
                    if slot_results[slot][1] is None:
                        t_now = time.perf_counter()
                        fe = _make_batch_fail_entry(slot, g_res, "call", t_now)
                        slot_results[slot] = (
                            "failed",
                            fe,
                            slot_results[slot][2],
                            t_now - slot_t_s0[slot],
                            (t_now - slot_t_s0[slot]) * 1000.0,
                        )

    outer_warn_cm = (
        contextlib.nullcontext()
        if ctx_aware_warn
        else _fast_direct_warnings_context(cfg, None, base_warn_filters, False)
    )
    with outer_warn_cm:
        try:
            runner.run(_drive_batch(), context=contextvars.Context())
        finally:
            _drain_runner_pending_tasks(runner, contextvars)
            loop = runner.get_loop()
            if (
                loop.is_closed()
                or loop.get_exception_handler() is not None
                or loop.get_task_factory() is not None
                or loop.get_debug()
            ):
                try:
                    runner.__exit__(None, None, None)
                except Exception:
                    pass
                async_runner_box[0] = None

    # Aggregate results in deterministic item order.
    for slot, idx in enumerate(batch_indices):
        it = all_items[idx]
        outcome, fail_entry, setup_dur_s, call_dur_s, total_ms = slot_results[slot]
        if record_phase_fn is not None:
            if setup_dur_s is not None:
                record_phase_fn(setup_dur_s, "setup", it.nodeid)
            if call_dur_s is not None:
                record_phase_fn(call_dur_s, "call", it.nodeid)
            record_phase_fn(0.0, "teardown", it.nodeid)
        if outcome == "passed":
            counts[0] += 1
            if prog_batcher is not None:
                prog_batcher.record(passed=1, file=rel_it)
        elif outcome == "skipped":
            counts[1] += 1
            if prog_batcher is not None:
                prog_batcher.record(skipped=1, file=rel_it)
        elif outcome == "xfailed":
            counts[2] += 1
            if prog_batcher is not None:
                prog_batcher.record(skipped=1, file=rel_it)
        if fail_entry is not None:
            failures.append(fail_entry)
            if prog_batcher is not None:
                prog_batcher.record(failed=1, file=rel_it)
            if record_final_failure_fn is not None:
                record_final_failure_fn(1)
        _record_item_duration(file_durations_ms, rel_it, it, total_ms)
        _clear_item_memory(it)
        if prev_lf_set:
            if rel_it in prev_lf_set:
                cleared_lastfailed.add(rel_it)
            if fail_entry is None and outcome in ("passed", "skipped", "xfailed"):
                if it.nodeid in prev_lf_set:
                    cleared_lastfailed.add(it.nodeid)


def _teardown_session_safely(
    cfg: Any,
    sess: Any,
    last_item: Any,
    build_fail_entry_fn: Any,
    failures: list[dict[str, Any]],
) -> None:
    if not sess._setupstate.stack:
        return
    from _pytest.runner import CallInfo

    td_call = CallInfo.from_call(
        lambda: sess._setupstate.teardown_exact(None),
        when="teardown",
    )
    if td_call.excinfo is not None:
        rep_item = last_item if last_item is not None else sess
        try:
            rep = cfg.hook.pytest_runtest_makereport(item=rep_item, call=td_call)
            failures.append(build_fail_entry_fn(rep, prefix_txt="error_teardown: ", track_pending=False))
        except Exception:
            failures.append({
                "node_id": getattr(rep_item, "nodeid", "<teardown>"),
                "duration_ms": round(float(getattr(td_call, "duration", 0.0) or 0.0) * 1000.0, 2),
                "stage": "teardown",
                "exc_type": getattr(td_call.excinfo.type, "__name__", "Exception"),
                "hit_project_code": False,
                "longrepr": f"error_teardown: {td_call.excinfo.getrepr()}",
            })


def _is_pytest_usage_error(exc: BaseException) -> bool:
    try:
        import pytest
        if isinstance(exc, pytest.UsageError):
            return True
    except Exception:
        pass
    try:
        from _pytest.config import UsageError
        if isinstance(exc, UsageError):
            return True
    except Exception:
        pass
    return False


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
    emit_test_cases: bool = False,
    reruns: int = 0,
    reruns_delay: float = 0.0,
    only_rerun: list[str] | None = None,
    snapshot_warn_unused: bool = False,
    snapshot_details: bool = False,
    maxfail: int | None = None,
    lf_active: bool = False,
    ff_active: bool = False,
    lf_nodeids: list[str] | None = None,
    has_async_tests: bool = False,
    capture_durations: bool = False,
    ignore_globs: list[str] | None = None,
    deselect: list[str] | None = None,
    basetemp: str | None = None,
    config_file: str | None = None,
    rootdir: str | None = None,
    disable_warnings: bool = False,
    import_mode: str | None = None,
    dist: str | None = None,
    plugins: list[str] | None = None,
    disable_plugin_autoload: bool = False,
    xdist_worker_id: str = "master",
    xdist_testrun_uid: str = "",
    subinterp_wid: int = 0,
    uses_hypothesis: bool | None = None,
    enable_cov: bool = False,
    cov_branch: bool = False,
    cov_sources: list[str] | None = None,
    cov_paths: list[list[str]] | tuple[tuple[str, ...], ...] | None = None,
    no_fast_asgi: bool = False,
    extra_cli_args: list[str] | None = None,
    replay_record: bool = False,
    async_io_concurrency: int = 1,
    hermetic_async_files: list[str] | None = None,
    cov_context: str | None = None,
    run_custom_runtestloop: bool = True,
    no_src_path: bool = False,
) -> dict[str, Any]:
    """Collect once in a fresh Session and build the fixture-scope execution plan."""
    t_col0 = time.perf_counter()
    root_real = os.path.realpath(str(root))
    eff_import_mode = _resolve_effective_import_mode(
        root, import_mode, override_ini=override_ini, config_file=config_file
    )
    _configure_sys_path(
        root,
        import_mode=eff_import_mode,
        no_src_path=no_src_path,
        override_ini=override_ini,
        config_file=config_file,
    )
    mutating_inline_snapshot = _is_mutating_inline_snapshot_mode(inline_snapshot_mode)

    # Guard gc.freeze() inside PEP 734 sub-interpreters on Python 3.14t.
    if in_subinterpreter:
        gc.freeze = lambda: None  # type: ignore[assignment]

    if not _check_pytest_direct_compat():
        disable_direct_call = True
        allow_symbolic_groups = False
    if replay_record:
        allow_symbolic_groups = False

    _install_fast_asgi_hook(no_fast_asgi=no_fast_asgi)

    import pytest
    from _pytest.config import _prepareconfig
    from _pytest.mark.structures import ParameterSet
    from _pytest.python import Class, Function, Module, PyCollector
    import _pytest.python as _py_mod

    _install_zero_assert_bypass(root, set(zero_assert_files))

    ao_toks_col = _read_active_addopts_tokens(root, override_ini=override_ini, config_file=config_file)
    cli_args: list[str] = ["-p", "no:junitxml", "-p", "no:lfplugin", "-p", "no:xdist"]
    # `faulthandler` refuses initialization inside sub-interpreters; force `--capture=sys` unless `-s`/`--capture=no`.
    if in_subinterpreter:
        cli_args.extend(["-p", "no:faulthandler"])
        capture_disabled = (
            "-s" in ao_toks_col
            or "--capture=no" in ao_toks_col
            or any(
                ao_toks_col[i] == "--capture" and i + 1 < len(ao_toks_col) and ao_toks_col[i + 1] == "no"
                for i in range(len(ao_toks_col))
            )
        )
        if not capture_disabled:
            cli_args.append("--capture=sys")
    discovered_plugins, plugin_meta = _discover_needed_plugins(
        root,
        inline_snapshot_mode=inline_snapshot_mode,
        has_empty_snapshot_call=has_empty_snapshot_call,
        uses_inline_snapshot=uses_inline_snapshot,
        snapshot_update=snapshot_update,
        snapshot_warn_unused=snapshot_warn_unused,
        snapshot_details=snapshot_details,
        has_async_tests=has_async_tests,
        override_ini=override_ini,
        config_file=config_file,
        cli_plugins=plugins,
        disable_plugin_autoload=disable_plugin_autoload,
        benchmark_disable=benchmark_disable,
        benchmark_skip=benchmark_skip,
        benchmark_only=benchmark_only,
    )
    inline_snapshot_loaded = bool(plugin_meta["inline_snapshot_loaded"])
    cli_args.extend(discovered_plugins)
    if not plugin_meta.get("terminal_disabled", False):
        cli_args.append("-q")
    if rootdir:
        cli_args.extend(["--rootdir", rootdir])
    if config_file:
        cli_args.extend(["-c", config_file])
    if disable_warnings:
        cli_args.append("--disable-warnings")
    if import_mode:
        cli_args.extend(["--import-mode", import_mode])
    if basetemp:
        _validate_basetemp_dir(root, basetemp)
        if in_subinterpreter:
            os.makedirs(basetemp, exist_ok=True)
        eff_bt = os.path.join(basetemp, f"gw{subinterp_wid}") if in_subinterpreter else basetemp
        cli_args.extend(["--basetemp", eff_bt])
    for ig in (ignores or ()):
        cli_args.extend(["--ignore", ig])
    for igg in (ignore_globs or ()):
        cli_args.extend(["--ignore-glob", igg])
    for ds in (deselect or ()):
        cli_args.extend(["--deselect", ds])
    for ov in (override_ini or ()):
        cli_args.extend(["-o", ov])
    for wf in (warnings_filters or ()):
        cli_args.extend(["-W", wf])
    if keyword:
        cli_args.extend(["-k", keyword])
    if markexpr:
        cli_args.extend(["-m", markexpr])
    if extra_cli_args:
        cli_args.extend(extra_cli_args)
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
            axes_names: tuple[tuple[str, ...], ...] = (),
            axes_ids: tuple[tuple[str, ...], ...] = (),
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
            self.axes_names = axes_names
            self.axes_ids = axes_ids

        def runtest(self) -> None:
            pass

    subinterp_cext_errors: list[str] = []
    collect_failures: list[dict[str, Any]] = []
    collect_skipped_box = [0]
    collect_skipped_cases: list[dict[str, Any]] = []
    sess_ref: list[Any] = [None]

    class _CollectionMonitor:
        _ryjin_internal_token = _INTERNAL_PLUGIN_TOKEN

        def pytest_collectreport(self, report: Any) -> None:
            if report.skipped:
                collect_skipped_box[0] += 1
                raw_nid = getattr(report, "nodeid", "") or ""
                loc = getattr(report, "location", None)
                loc_file = str(loc[0]) if isinstance(loc, tuple) and len(loc) >= 1 and loc[0] else ""
                c_cls, c_name = _split_collect_nodeid_for_junit(raw_nid, loc_file, root_real)
                skip_txt = getattr(report, "longreprtext", None) or str(getattr(report, "longrepr", "") or "")
                collect_skipped_cases.append({
                    "node_id": raw_nid,
                    "file": "",
                    "classname": c_cls,
                    "name": c_name,
                    "status": "skipped",
                    "duration_ms": round(float(getattr(report, "duration", 0.0) or 0.0) * 1000.0, 2),
                    "retries": 0,
                    "flaky": False,
                    "message": "collection skipped",
                    "trace": _scrub_secrets_in_text(skip_txt) if skip_txt else None,
                    "stdout": None,
                    "stderr": None,
                    "rerun_traces": [],
                })
            elif report.failed:
                txt = getattr(report, "longreprtext", None) or str(report.longrepr)
                exc_name = _extract_exc_type_from_report(report, txt, "collect")
                cf_entry: dict[str, Any] = {
                    "node_id": getattr(report, "nodeid", "") or "<collection>",
                    "duration_ms": round(float(getattr(report, "duration", 0.0) or 0.0) * 1000.0, 2),
                    "stage": "collect",
                    "exc_type": exc_name,
                    "hit_project_code": False,
                    "longrepr": _scrub_secrets_in_text(txt),
                }
                if _is_first_party_missing_symbol(exc_name, None, txt, root_real):
                    cf_entry["first_party_missing_symbol"] = True
                collect_failures.append(cf_entry)
                if in_subinterpreter and _is_pep734_cext_error(txt):
                    subinterp_cext_errors.append(txt)
                    # Stop collecting immediately after the first incompatible C-extension.
                    if sess_ref[0] is not None:
                        sess_ref[0].shouldstop = "pep734 single-phase C-extension fallback"

        def pytest_exception_interact(self, node: Any, call: Any, report: Any) -> None:
            if not report.failed or getattr(call, "excinfo", None) is None:
                return
            if not collect_failures:
                return
            nid = getattr(report, "nodeid", "") or getattr(node, "nodeid", "") or "<collection>"
            exc_type = call.excinfo.type
            exc_val = call.excinfo.value
            exc_name = getattr(exc_type, "__name__", str(exc_type))
            for cf in reversed(collect_failures):
                if cf["node_id"] == nid:
                    cf["exc_type"] = exc_name
                    if _is_first_party_missing_symbol(exc_type, exc_val, str(cf.get("longrepr") or ""), root_real):
                        cf["first_party_missing_symbol"] = True
                    break

    import_cov: dict[str, set[int]] = {}
    import_branches: dict[str, set[tuple[int, int]]] = {}
    collection_symbols: set[tuple[str, str]] = set()
    import_cov_ctrl: _ScopedCoverageController | None = None
    if enable_cov or replay_record:
        import_cov_ctrl = _ScopedCoverageController(
            root_real=root_real,
            cov_sources=cov_sources,
            enable_cov=enable_cov,
            track_dyn_reach=False,
            active_test_rel=[""],
            cov_hits=import_cov,
            dyn_reach={},
            track_project_hit=False,
            cov_branch=cov_branch,
            branch_arcs=import_branches,
            cov_paths=cov_paths,
            replay_record=replay_record,
        )
        if replay_record:
            def _rec_col_sym(code: types.CodeType, rel: str) -> None:
                if not rel:
                    return
                collection_symbols.add((rel, "<module>"))
                qn = getattr(code, "co_qualname", None) or getattr(code, "co_name", "")
                if not qn or qn == "<module>":
                    return
                if ".<locals>." in qn:
                    qn = qn.split(".<locals>.", 1)[0]
                if qn and not qn.startswith("<"):
                    collection_symbols.add((rel, qn))

            import_cov_ctrl._replay_observer = _rec_col_sym
        import_cov_ctrl.install()

    collection_data_files: dict[str, tuple[int, int]] = {}
    _col_root_key = _canonical_fs_key(root_real)
    _col_root_prefix = _col_root_key if _col_root_key.endswith(os.sep) else _col_root_key + os.sep
    orig_builtin_open = builtins.open
    orig_io_open = io.open

    def _record_collection_data_file(file_arg: Any, mode: Any) -> None:
        if not isinstance(file_arg, (str, bytes, os.PathLike)):
            return
        if isinstance(mode, str) and any(ch in mode for ch in ("w", "a", "x")):
            return
        try:
            p_str = os.fsdecode(file_arg)
        except Exception:
            return
        if not p_str or p_str.endswith((".py", ".pyc", ".pyo")):
            return
        real = _canonical_fs_key(p_str)
        if not real.startswith(_col_root_prefix):
            return
        rel = real[len(_col_root_prefix) :].replace("\\", "/")
        if not rel or _is_excluded_rel_parts(rel) or ".ryjin_cache" in rel or ".pytest_cache" in rel:
            return
        try:
            st = os.stat(real)
            collection_data_files[real] = (st.st_mtime_ns, st.st_size)
        except OSError:
            pass

    def _tracked_open(file: Any, mode: str = "r", *args: Any, **kwargs: Any) -> Any:
        _record_collection_data_file(file, mode)
        return orig_io_open(file, mode, *args, **kwargs)

    builtins.open = _tracked_open  # type: ignore[assignment]
    io.open = _tracked_open  # type: ignore[assignment]

    orig_genfunctions = PyCollector._genfunctions
    orig_py_collect_file = _py_mod.pytest_collect_file
    detector_plugin = _CollectionMonitor()
    cfg = None
    eff_dist: str | None = dist
    _built_ok = False
    try:
        # Suppress pytest11 autoload only during config creation so child pytest runs stay unaffected.
        _prev_autoload = os.environ.get("PYTEST_DISABLE_PLUGIN_AUTOLOAD")
        os.environ["PYTEST_DISABLE_PLUGIN_AUTOLOAD"] = "1"
        try:
            cfg = _prepareconfig(
                cli_args,
                plugins=[
                    _RyjinEntrypointLoader(plugin_meta.get("entrypoint_names") or ()),
                    _RyjinBuiltinFlagsPlugin(
                        benchmark_disable=benchmark_disable,
                        benchmark_skip=benchmark_skip,
                        benchmark_only=benchmark_only,
                        syrupy_loaded=bool(plugin_meta["syrupy_loaded"]),
                        inline_snapshot_loaded=inline_snapshot_loaded,
                        benchmark_loaded=bool(plugin_meta["benchmark_loaded"]),
                        split_loaded=bool(plugin_meta["split_loaded"]),
                        randomly_loaded=bool(plugin_meta["randomly_loaded"]),
                        timeout_loaded=bool(plugin_meta.get("timeout_loaded", False)),
                        numprocesses_default=(int(n_workers) if int(n_workers) > 1 else None),
                        inline_snapshot_default=(inline_snapshot_mode if inline_snapshot_mode else None),
                    ),
                    _make_xdist_compat_plugin(xdist_worker_id, xdist_testrun_uid, worker_count=n_workers),
                ],
            )
            cfg._do_configure()
        finally:
            if disable_plugin_autoload:
                os.environ["PYTEST_DISABLE_PLUGIN_AUTOLOAD"] = "1"
            elif _prev_autoload is not None:
                os.environ["PYTEST_DISABLE_PLUGIN_AUTOLOAD"] = _prev_autoload
            else:
                os.environ.pop("PYTEST_DISABLE_PLUGIN_AUTOLOAD", None)
        raw_cfg_dist = getattr(cfg.option, "ryjin_dist", None)
        eff_dist = dist if dist is not None else (str(raw_cfg_dist).strip() if raw_cfg_dist else None)
        eff_maxfail = int(maxfail) if maxfail is not None else max(0, int(cfg.getvalue("maxfail") or 0))
        if maxfail is not None:
            cfg.option.maxfail = eff_maxfail
        cfg.pluginmanager.register(detector_plugin, "ryjin_subinterp_cext_detector")
        syrupy_loaded = bool(cfg.pluginmanager.hasplugin("syrupy"))

        opt_reruns = int(getattr(cfg.option, "ryjin_reruns", 0) or 0)
        eff_default_reruns = max(0, int(reruns) if reruns > 0 else opt_reruns)
        opt_delay = float(getattr(cfg.option, "ryjin_reruns_delay", 0.0) or 0.0)
        eff_default_delay = max(0.0, float(reruns_delay) if reruns_delay > 0.0 else opt_delay)
        opt_only = list(getattr(cfg.option, "ryjin_only_rerun", None) or [])
        eff_only_rerun = list(dict.fromkeys([*opt_only, *(only_rerun or ())]))
        compiled_only_rerun: list[re.Pattern[str]] = []
        for pat in eff_only_rerun:
            try:
                compiled_only_rerun.append(re.compile(str(pat)))
            except re.error as exc:
                raise ValueError(f"invalid --only-rerun regex {pat!r}: {exc}") from exc

        eff_mark = cfg.option.markexpr or ""
        eff_kw = cfg.option.keyword or ""
        try:
            m_ast = ast.parse(eff_mark, mode="eval") if eff_mark else None
        except SyntaxError:
            m_ast = None

        def _is_builtin_safe_hookimpl(impl: Any) -> bool:
            pname = impl.plugin_name or ""
            fmod = getattr(impl.function, "__module__", "") or ""
            plug = getattr(impl, "plugin", None)
            if isinstance(plug, _RyjinBuiltinFlagsPlugin):
                return not (benchmark_only or bool(getattr(cfg.option, "benchmark_only", False)))
            return (
                pname in BUILTIN_SAFE_PLUGINS
                or pname.startswith("_pytest.")
                or fmod.startswith("_pytest.")
                or getattr(plug, "_ryjin_internal_token", None) is _INTERNAL_PLUGIN_TOKEN
            )

        def _is_codspeed_active(cfg_obj: Any) -> bool:
            if os.environ.get("CODSPEED_ENV") is not None:
                return True
            try:
                return bool(cfg_obj.getoption("--codspeed", default=False))
            except Exception:
                return False

        def _is_logfire_tracing_active(cfg_obj: Any) -> bool:
            try:
                if cfg_obj.getoption("--no-logfire", default=False):
                    return False
                if cfg_obj.getoption("--logfire", default=False):
                    return True
                try:
                    if cfg_obj.getini("logfire"):
                        return True
                except Exception:
                    pass
                if os.environ.get("CI", "").lower() in ("true", "1") and bool(os.environ.get("LOGFIRE_TOKEN")):
                    return True
                return False
            except Exception:
                return True

        codspeed_active = _is_codspeed_active(cfg)
        logfire_tracing_active = _is_logfire_tracing_active(cfg)

        def extract_direct_hooks(hname: str, allowed_args: set[str]) -> tuple[list[tuple[Any, tuple[str, ...]]], list[str]]:
            direct_fns: list[tuple[Any, tuple[str, ...]]] = []
            blocking: list[str] = []
            for impl in getattr(cfg.hook, hname).get_hookimpls():
                pname = impl.plugin_name or ""
                if _is_builtin_safe_hookimpl(impl):
                    continue
                fmod = getattr(impl.function, "__module__", "") or ""
                if (
                    (not codspeed_active)
                    and hname == "pytest_collection_modifyitems"
                    and fmod == "pytest_codspeed.plugin"
                ):
                    continue
                if hname == "pytest_collection_modifyitems" and (
                    (hyp_inactive_pre and fmod == "_hypothesis_pytestplugin")
                    or fmod == "time_machine"
                ):
                    continue
                if impl.hookwrapper or impl.wrapper or not set(impl.argnames).issubset(allowed_args):
                    blocking.append(f"{hname}:{pname}")
                else:
                    direct_fns.append((impl.function, tuple(impl.argnames)))
            return direct_fns, blocking

        has_hyp_plugin = bool(
            cfg.pluginmanager.hasplugin("hypothesispytest")
            or cfg.pluginmanager.hasplugin("_hypothesis_pytestplugin")
            or any(
                (getattr(impl.function, "__module__", "") or "") == "_hypothesis_pytestplugin"
                for impl in cfg.hook.pytest_runtest_call.get_hookimpls()
            )
        )
        if not has_hyp_plugin:
            hyp_inactive_pre = True
        elif uses_hypothesis is not None:
            hyp_inactive_pre = ("hypothesis" not in sys.modules) and (not uses_hypothesis)
        else:
            hyp_inactive_pre = ("hypothesis" not in sys.modules) and not _suite_references_hypothesis(
                root, targets, ignores, collected_rels=None
            )
        hyp_inactive_post = hyp_inactive_pre

        def has_any_custom_hook(hname: str) -> bool:
            for impl in getattr(cfg.hook, hname).get_hookimpls():
                if _is_builtin_safe_hookimpl(impl):
                    continue
                fmod = getattr(impl.function, "__module__", "") or ""
                if (
                    hyp_inactive_pre
                    and hname in ("pytest_runtest_call", "pytest_runtest_makereport", "pytest_collection_modifyitems")
                    and fmod == "_hypothesis_pytestplugin"
                ):
                    continue
                if (
                    (not codspeed_active)
                    and hname == "pytest_sessionfinish"
                    and fmod == "pytest_codspeed.plugin"
                ):
                    continue
                if (
                    (not logfire_tracing_active)
                    and hname == "pytest_sessionfinish"
                    and fmod == "logfire._internal.integrations.pytest"
                ):
                    continue
                return True
            return False

        pytest_timeout_active = _has_active_pytest_timeout(cfg)
        pytest_timeout_blocking = _has_blocking_pytest_timeout_feature(cfg)

        def has_any_direct_blocking_hook(hname: str) -> bool:
            for impl in getattr(cfg.hook, hname).get_hookimpls():
                if _is_builtin_safe_hookimpl(impl):
                    continue
                fmod = getattr(impl.function, "__module__", "") or ""
                if hname in ("pytest_pyfunc_call", "pytest_fixture_setup") and fmod in (
                    "anyio.pytest_plugin",
                    "pytest_asyncio.plugin",
                ):
                    continue
                if (
                    hyp_inactive_post
                    and hname in ("pytest_runtest_call", "pytest_runtest_makereport", "pytest_collection_modifyitems")
                    and fmod == "_hypothesis_pytestplugin"
                ):
                    continue
                if (
                    hname in ("pytest_runtest_protocol", "pytest_runtest_call")
                    and fmod == "pytest_timeout"
                    and not pytest_timeout_blocking
                ):
                    continue
                if (
                    (not codspeed_active)
                    and hname == "pytest_runtest_protocol"
                    and fmod == "pytest_codspeed.plugin"
                ):
                    continue
                if (not logfire_tracing_active) and fmod == "logfire._internal.integrations.pytest":
                    continue
                return True
            return False

        _DIRECT_CALL_BLOCKED_HOOKS = (
            "pytest_runtestloop",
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
            "pytest_fixture_setup",
            "pytest_fixture_post_finalizer",
        )

        _, m_b = extract_direct_hooks("pytest_collection_modifyitems", set())
        _, g_b = extract_direct_hooks("pytest_generate_tests", set())
        pre_collect_direct_ok = (not disable_direct_call) and (
            not any(has_any_direct_blocking_hook(hn) for hn in _DIRECT_CALL_BLOCKED_HOOKS)
        )
        has_conftest_hooks = _repo_has_conftest_hooks(root)
        has_explicit_node_id = any("::" in t for t in targets)
        can_vectorize = (
            pre_collect_direct_ok
            and allow_symbolic_groups
            and not pytest_timeout_active
            and not mutating_inline_snapshot
            and not snapshot_update
            and not (syrupy_loaded and snapshot_warn_unused)
            and eff_default_reruns == 0
            and not has_conftest_hooks
            and not (m_b or g_b)
            and not eff_kw
            and not eff_mark
            and not has_explicit_node_id
            and randomly_seed is None
            and not lf_active
            and not ff_active
            and not capture_durations
            and not deselect
            and not bool(getattr(cfg.option, "deselect", None))
            and not bool(getattr(sys.flags, "context_aware_warnings", 0))
            and eff_dist not in ("loadfile", "loadscope")
        )

        sess = pytest.Session.from_config(cfg)
        sess_ref[0] = sess
        cfg.hook.pytest_sessionstart(session=sess)
        if not _check_pytest_direct_compat(cfg=cfg, sess=sess):
            disable_direct_call = True
            allow_symbolic_groups = False
            can_vectorize = False
        parent_base = cfg._tmp_path_factory.getbasetemp() if hasattr(cfg, "_tmp_path_factory") else None
        fm = sess._fixturemanager
        raw_fmap = getattr(fm, "_arg2node2fixturedefs", getattr(fm, "_arg2fixturedefs", {}))

        _SymIdMaker = getattr(_py_mod, "IdMaker", None) if can_vectorize else None
        if _SymIdMaker is None:
            can_vectorize = False
            _sym_im_has_func_name = False
        else:
            _sym_im_has_func_name = "func_name" in inspect.signature(_SymIdMaker).parameters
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
            if any(
                not _is_builtin_safe_hookimpl(impl)
                for impl in _get_hook_impls(cfg, "pytest_runtestloop")
            ):
                return orig_genfunctions(self, name, funcobj)

            if (
                inspect.iscoroutinefunction(funcobj)
                or inspect.isasyncgenfunction(funcobj)
                or inspect.isgeneratorfunction(funcobj)
                or hasattr(funcobj, "is_hypothesis_test")
            ):
                return orig_genfunctions(self, name, funcobj)
            if fn_marks & {"skip", "skipif", "xfail", "timeout", "usefixtures", "filterwarnings", "flaky", "xdist_group", "time_machine", "freeze_time"}:
                return orig_genfunctions(self, name, funcobj)

            cls_obj = None
            if isinstance(self, Class):
                cls_obj = self.obj
                if any(hasattr(cls_obj, h) for h in ("setup_class", "teardown_class", "setup_method", "teardown_method", "setUp", "tearDown", "pytest_generate_tests")):
                    return orig_genfunctions(self, name, funcobj)
            mod_p = self if isinstance(self, Module) else self.getparent(Module)
            if mod_p is not None and any(hasattr(mod_p.obj, h) for h in ("setup_module", "teardown_module", "setup_function", "teardown_function", "pytest_generate_tests")):
                return orig_genfunctions(self, name, funcobj)

            if hasattr(fm, "_getautousenames") and any(True for _ in fm._getautousenames(self)):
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

            # Match pytest's function -> class -> module marker order for canonical IDs.
            p_marks = [
                m for m in rm if getattr(m, "name", "") == "parametrize"
            ] + list(self.iter_markers(name="parametrize"))
            if not p_marks:
                return orig_genfunctions(self, name, funcobj)

            raw_axes: list[tuple[Any, Any, Any, tuple[str, ...], bool, list[Any], list[Any], list[int], Any, list[Any] | None]] = []
            seen_args: set[str] = set()
            bail_out = False
            # Pass 1: validate structure and eligibility before running any callable ids=.
            for pm in p_marks:
                if (
                    len(pm.args) < 2
                    or len(pm.args) > 5
                    or any(k not in ("indirect", "ids", "scope") for k in pm.kwargs)
                ):
                    bail_out = True
                    break
                has_pos_indirect = len(pm.args) >= 3
                has_pos_ids = len(pm.args) >= 4
                has_pos_scope = len(pm.args) >= 5
                if (
                    (has_pos_indirect and "indirect" in pm.kwargs)
                    or (has_pos_ids and "ids" in pm.kwargs)
                    or (has_pos_scope and "scope" in pm.kwargs)
                ):
                    bail_out = True
                    break
                eff_indirect = pm.args[2] if has_pos_indirect else pm.kwargs.get("indirect", False)
                eff_ids = pm.args[3] if has_pos_ids else pm.kwargs.get("ids", None)
                eff_scope = pm.args[4] if has_pos_scope else pm.kwargs.get("scope", None)
                if eff_indirect or eff_scope:
                    bail_out = True
                    break
                raw_an, raw_av = pm.args[0], pm.args[1]
                an_tuple = (
                    tuple(x.strip() for x in raw_an.split(",") if x.strip())
                    if isinstance(raw_an, str)
                    else tuple(raw_an)
                )
                if not an_tuple or "request" in an_tuple or any(a in seen_args for a in an_tuple):
                    bail_out = True
                    break
                seen_args.update(an_tuple)
                is_multi = len(an_tuple) > 1
                # Avoid consuming lazy generators or iterators before bail-out checks complete.
                if not isinstance(raw_av, (list, tuple, range)):
                    bail_out = True
                    break
                av_list = list(raw_av) if isinstance(raw_av, range) else raw_av

                src_mark = getattr(pm, "_param_ids_from", None)
                pre_gen = getattr(src_mark, "_param_ids_generated", None) if src_mark is not None else None
                if pre_gen is not None:
                    eff_ids = list(pre_gen)

                if eff_ids is None:
                    idfn_val: Any = None
                    ids_val: list[Any] | None = None
                elif callable(eff_ids):
                    idfn_val = eff_ids
                    ids_val = None
                elif isinstance(eff_ids, (list, tuple)):
                    idfn_val = None
                    ids_val = list(eff_ids)
                else:
                    bail_out = True
                    break

                clean_vals: list[Any] = []
                all_psets: list[Any] = []
                kept_indices: list[int] = []
                for idx_v, v in enumerate(av_list):
                    if isinstance(v, ParameterSet):
                        if len(v.values) != len(an_tuple):
                            bail_out = True
                            break
                        if v.id is not None and not isinstance(v.id, str):
                            bail_out = True
                            break
                        # Preserve duplicate-ID numbering across mark-pruned items.
                        all_psets.append(ParameterSet(values=tuple(v.values), marks=(), id=v.id))
                        if v.marks:
                            pm_names = {mk.name for mk in v.marks if hasattr(mk, "name")}
                            if (
                                m_ast is not None
                                and _eval_kleene_mark(m_ast, fn_marks | pm_names, allow_unknown=False) is False
                            ):
                                continue
                            bail_out = True
                            break
                        clean_vals.append(v.values if is_multi else v.values[0])
                        kept_indices.append(idx_v)
                    else:
                        if is_multi:
                            try:
                                tup_v = tuple(v)
                            except TypeError:
                                bail_out = True
                                break
                            if len(tup_v) != len(an_tuple):
                                bail_out = True
                                break
                        else:
                            tup_v = (v,)
                        all_psets.append(ParameterSet(values=tup_v, marks=(), id=None))
                        clean_vals.append(v)
                        kept_indices.append(idx_v)
                if bail_out:
                    break
                if ids_val is not None:
                    if (len(ids_val) != len(all_psets) and len(ids_val) != 0) or any(
                        type(x).__name__ == "_HiddenParam" for x in ids_val
                    ):
                        bail_out = True
                        break
                raw_axes.append(
                    (
                        pm,
                        src_mark,
                        pre_gen,
                        an_tuple,
                        is_multi,
                        clean_vals,
                        all_psets,
                        kept_indices,
                        idfn_val,
                        ids_val,
                    )
                )

            if bail_out:
                return orig_genfunctions(self, name, funcobj)

            for idx_p, pname in enumerate(req_params):
                if pname not in seen_args:
                    has_def = (idx_p >= non_default_cutoff and idx_p < (co.co_argcount - start_v)) or (pname in kw_defaults)
                    if pname in raw_fmap or not has_def:
                        return orig_genfunctions(self, name, funcobj)

            # Pass 2: resolve non-callable axes before invoking any user callable ids=.
            resolved_ids_by_idx: dict[int, list[Any]] = {}

            def _fallback_preserving_ids() -> Any:
                saved_attrs: list[tuple[Any, Any, Any]] = []
                try:
                    for ax_i, all_ids_i in resolved_ids_by_idx.items():
                        pm_i, src_mark_i, pre_gen_i = raw_axes[ax_i][0], raw_axes[ax_i][1], raw_axes[ax_i][2]
                        if src_mark_i is not None and pre_gen_i is None:
                            object.__setattr__(src_mark_i, "_param_ids_generated", all_ids_i)
                        elif src_mark_i is None:
                            saved_attrs.append(
                                (
                                    pm_i,
                                    getattr(pm_i, "_param_ids_from", None),
                                    getattr(pm_i, "_param_ids_generated", None),
                                )
                            )
                            object.__setattr__(pm_i, "_param_ids_from", pm_i)
                            object.__setattr__(pm_i, "_param_ids_generated", all_ids_i)
                    return iter(list(orig_genfunctions(self, name, funcobj)))
                finally:
                    for pm_i, old_from, old_gen in saved_attrs:
                        object.__setattr__(pm_i, "_param_ids_from", old_from)
                        object.__setattr__(pm_i, "_param_ids_generated", old_gen)

            non_callable_idxs = [i for i, ax in enumerate(raw_axes) if ax[8] is None]
            callable_idxs = [i for i, ax in enumerate(raw_axes) if ax[8] is not None]
            for ax_i in (*non_callable_idxs, *callable_idxs):
                pm, src_mark, pre_gen, an_tuple, _is_multi, _clean_vals, all_psets, _kept_indices, idfn_val, ids_val = raw_axes[ax_i]
                im_kwargs: dict[str, Any] = {
                    "argnames": an_tuple,
                    "parametersets": all_psets,
                    "idfn": idfn_val,
                    "ids": ids_val,
                    "config": cfg,
                    "nodeid": f"{self.nodeid}::{name}",
                }
                if _sym_im_has_func_name:
                    im_kwargs["func_name"] = name
                if idfn_val is None:
                    try:
                        im = _SymIdMaker(**im_kwargs)
                        all_ids = im.make_unique_parameterset_ids()
                    except BaseException:
                        return orig_genfunctions(self, name, funcobj)
                else:
                    try:
                        im = _SymIdMaker(**im_kwargs)
                    except TypeError:
                        return _fallback_preserving_ids()
                    all_ids = im.make_unique_parameterset_ids()
                if all(isinstance(x, str) for x in all_ids):
                    if src_mark is not None and pre_gen is None:
                        object.__setattr__(src_mark, "_param_ids_generated", all_ids)
                    resolved_ids_by_idx[ax_i] = all_ids
                else:
                    return _fallback_preserving_ids()

            axes_names: list[tuple[str, ...]] = []
            axes_vals: list[list[Any]] = []
            axes_ids: list[tuple[str, ...]] = []
            axis_multi: list[bool] = []
            for ax_i, ax in enumerate(raw_axes):
                an_tuple, is_multi, clean_vals, kept_indices = ax[3], ax[4], ax[5], ax[7]
                if not clean_vals:
                    return iter(())
                all_ids = resolved_ids_by_idx[ax_i]
                axes_names.append(an_tuple)
                axes_vals.append(clean_vals)
                axes_ids.append(tuple(all_ids[i] for i in kept_indices))
                axis_multi.append(is_multi)

            if (
                emit_test_cases
                and len(axes_ids) > 1
                and sum(1 for ids in axes_ids if any("-" in s for s in ids)) > 1
            ):
                return _fallback_preserving_ids()

            flat_argnames = tuple(a for grp in axes_names for a in grp)
            positional_exact = flat_argnames == tuple(req_params)
            inner_prod = 1
            for ax in axes_vals[1:]:
                inner_prod *= len(ax)
            outer_len = len(axes_vals[0])
            eff_target_slice = target_slice
            total_param_cases = outer_len * inner_prod
            if n_workers > 1 and total_param_cases <= 256:
                eff_target_slice = min(
                    eff_target_slice,
                    max(1, total_param_cases // (4 * max(1, n_workers))),
                )
            outer_step = max(1, eff_target_slice // max(1, inner_prod))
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
                        axes_names=tuple(axes_names),
                        axes_ids=tuple(axes_ids),
                    )
                )
            return iter(groups)

        PyCollector._genfunctions = _symbolic_genfunctions
        cfg.hook.pytest_collection(session=sess)
        _built_ok = True
    finally:
        builtins.open = orig_builtin_open  # type: ignore[assignment]
        io.open = orig_io_open  # type: ignore[assignment]
        if import_cov_ctrl is not None and replay_record:
            for _mod in list(sys.modules.values()):
                if isinstance(_mf := getattr(_mod, "__file__", None), str) and _mf:
                    _, _, _mrel = import_cov_ctrl._classify(_mf)
                    if _mrel:
                        collection_symbols.add((_mrel, "<module>"))
        if import_cov_ctrl is not None and not _built_ok:
            import_cov_ctrl.uninstall()
        if cfg is not None and detector_plugin is not None:
            try:
                cfg.pluginmanager.unregister(detector_plugin)
            except Exception:
                pass
        if not _built_ok and cfg is not None:
            try:
                _tr = cfg.pluginmanager.get_plugin("terminalreporter")
                if _tr is not None:
                    cfg.pluginmanager.unregister(_tr)
            except Exception:
                pass
            try:
                cfg._ensure_unconfigure()
            except Exception:
                pass
        PyCollector._genfunctions = orig_genfunctions
        _py_mod.pytest_collect_file = orig_py_collect_file

    collect_ms = round((time.perf_counter() - t_col0) * 1000.0, 2)

    try:
        # Propagate single-phase C-extension ImportError so the caller can fall back to the fork backend.
        if subinterp_cext_errors:
            raise ImportError(subinterp_cext_errors[0])

        # Halt immediately on collection errors unless --continue-on-collection-errors is set.
        if sess.testsfailed and not cfg.getvalue("continue_on_collection_errors"):
            return {
                "collection_failed": True,
                "collect_failures": collect_failures,
                "cfg": cfg,
                "sess": sess,
                "collect_ms": collect_ms,
                "eff_maxfail": eff_maxfail,
            }

        root_real = os.path.realpath(str(root))
        global _ACTIVE_PYTHON_FILES, _COLLECTED_TEST_RELS
        try:
            cfg_py_files = tuple(str(p) for p in (cfg.getini("python_files") or ()) if str(p).strip())
        except Exception:
            cfg_py_files = ()
        _ACTIVE_PYTHON_FILES = cfg_py_files or ("test_*.py", "*_test.py")

        def _is_doctest_item(it: Any) -> bool:
            mod = type(it).__module__ or ""
            return mod == "_pytest.doctest" or type(it).__name__.startswith("Doctest")

        _COLLECTED_TEST_RELS = {
            _normalize_rel_posix(str(it.path), root_real)
            for it in sess.items
            if not _is_doctest_item(it)
        }
        lf_set = set(lf_nodeids or ())
        lf_file_set = {nid.replace("\\", "/") for nid in lf_set if "::" not in nid}

        def _item_in_lf(it: Any) -> bool:
            if not lf_set:
                return False
            return (
                it.nodeid in lf_set
                or _normalize_rel_posix(str(it.path), root_real) in lf_file_set
            )

        if lf_active and lf_set:
            previously_failed = [it for it in sess.items if _item_in_lf(it)]
            previously_passed = [it for it in sess.items if not _item_in_lf(it)]
            if previously_failed:
                cfg.hook.pytest_deselected(items=previously_passed)
                sess.items[:] = previously_failed

        all_runtestloop_impls = _get_hook_impls(cfg, "pytest_runtestloop")
        custom_runtestloop_impls = [
            impl
            for impl in all_runtestloop_impls
            if not _is_builtin_safe_hookimpl(impl)
        ]
        if in_subinterpreter and custom_runtestloop_impls:
            return {
                "collection_failed": False,
                "has_custom_runtestloop": True,
                "cfg": cfg,
                "sess": sess,
                "collect_ms": collect_ms,
                "eff_maxfail": eff_maxfail,
            }
        rtl_wrapper_finishers: list[Any] = []
        if run_custom_runtestloop and not in_subinterpreter and custom_runtestloop_impls:
            rtl_wrappers = [
                impl
                for impl in custom_runtestloop_impls
                if impl.hookwrapper or impl.wrapper
            ]
            non_wrapper_runtestloop_impls = [
                impl
                for impl in all_runtestloop_impls
                if not impl.hookwrapper and not impl.wrapper
            ]
            runtestloop_handled = False
            runtestloop_failures: list[dict[str, Any]] = []
            started_rtl_wrappers: list[tuple[Any, Any]] = []
            rtl_exc_obj: BaseException | None = None
            rtl_result_val: Any = None
            try:
                # Start wrappers in Pluggy call order (outermost first).
                for wimpl in reversed(rtl_wrappers):
                    gen = _call_hookimpl_with_avail(wimpl, {"session": sess})
                    next(gen)
                    started_rtl_wrappers.append((wimpl, gen))
                # Respect Pluggy first-result ordering: stop at pytest's builtin loop so trylast hooks do not preempt it.
                for impl in reversed(non_wrapper_runtestloop_impls):
                    if _is_builtin_safe_hookimpl(impl):
                        break
                    res_rtl = _call_hookimpl_with_avail(impl, {"session": sess})
                    if res_rtl is not None:
                        runtestloop_handled = True
                        rtl_result_val = res_rtl
                        break
            except BaseException as rtl_exc:
                if _is_pytest_usage_error(rtl_exc) or isinstance(rtl_exc, (KeyboardInterrupt, SystemExit)):
                    _safe_unconfigure(cfg)
                    raise
                rtl_exc_obj = rtl_exc
                runtestloop_handled = True

            def _drive_rtl_wrappers(
                wrappers: list[tuple[Any, Any]],
                res_val: Any,
                exc_val: BaseException | None,
            ) -> tuple[Any, BaseException | None]:
                import pluggy as _pluggy_mod

                cur_res = res_val
                cur_exc = exc_val
                for wimpl, gen in reversed(wrappers):
                    try:
                        if wimpl.hookwrapper:
                            outcome = _pluggy_mod.Result(cur_res, cur_exc)
                            try:
                                gen.send(outcome)
                            except StopIteration:
                                cur_exc = outcome.exception
                                cur_res = None if cur_exc is not None else outcome.get_result()
                        else:
                            try:
                                if cur_exc is not None:
                                    cur_res = gen.throw(cur_exc)
                                else:
                                    cur_res = gen.send(cur_res)
                                cur_exc = None
                            except StopIteration as stop:
                                cur_res = stop.value
                                cur_exc = None
                    except BaseException as w_exc:
                        cur_exc = w_exc
                        cur_res = None
                return cur_res, cur_exc

            if runtestloop_handled:
                if started_rtl_wrappers:
                    rtl_result_val, rtl_exc_obj = _drive_rtl_wrappers(
                        started_rtl_wrappers, rtl_result_val, rtl_exc_obj
                    )
                if rtl_exc_obj is not None:
                    if _is_pytest_usage_error(rtl_exc_obj) or isinstance(
                        rtl_exc_obj, (KeyboardInterrupt, SystemExit)
                    ):
                        _safe_unconfigure(cfg)
                        raise rtl_exc_obj
                    sess.testsfailed = int(getattr(sess, "testsfailed", 0) or 0) + 1
                    tb_rtl = "".join(
                        traceback.format_exception(
                            type(rtl_exc_obj), rtl_exc_obj, rtl_exc_obj.__traceback__
                        )
                    )
                    runtestloop_failures.append(
                        {
                            "node_id": "<pytest_runtestloop>",
                            "longrepr": _scrub_secrets_in_text(
                                tb_rtl,
                                _collect_exc_secret_values(rtl_exc_obj, root_real),
                            ),
                        }
                    )
                report_header_lines = (
                    _collect_report_header_lines(cfg, root_real)
                    if _has_conftest_hook(cfg, "pytest_report_header", root_real)
                    else []
                )
                # Harvest Python 3.11 coverage.py ctracer hits before snapshotting import_cov/import_branches.
                if import_cov_ctrl is not None:
                    import_cov_ctrl.uninstall()
                return {
                    "collection_failed": False,
                    "runtestloop_handled": True,
                    "has_custom_runtestloop": True,
                    "runtestloop_failures": runtestloop_failures,
                    "cfg": cfg,
                    "sess": sess,
                    "all_items": list(sess.items),
                    "units": [],
                    "pinned_w0": [],
                    "report_header_lines": report_header_lines,
                    "collect_ms": collect_ms,
                    "eff_maxfail": eff_maxfail,
                    "collected_test_files": sorted(_COLLECTED_TEST_RELS),
                    "import_cov": {k: set(v) for k, v in import_cov.items()},
                    "import_branches": {k: set(v) for k, v in import_branches.items()},
                    "collect_skipped_cases": collect_skipped_cases,
                }
            if started_rtl_wrappers:
                _saved_wrappers = list(started_rtl_wrappers)
                rtl_wrapper_finishers.append(
                    lambda: _drive_rtl_wrappers(_saved_wrappers, True, None)
                )
    finally:
        if import_cov_ctrl is not None:
            import_cov_ctrl.uninstall()

    # Re-audit hooks after collection so conftest-defined hooks are always observed.
    if not has_hyp_plugin:
        hyp_inactive_post = True
    elif uses_hypothesis is not None:
        hyp_inactive_post = (
            ("hypothesis" not in sys.modules)
            and (not uses_hypothesis)
            and not any(
                "hypothesis" in getattr(getattr(it, "module", None), "__dict__", ())
                or getattr(getattr(it, "obj", None), "is_hypothesis_test", False)
                for it in sess.items
            )
        )
    else:
        hyp_inactive_post = ("hypothesis" not in sys.modules) and not _suite_references_hypothesis(
            root, targets, ignores, collected_rels=_COLLECTED_TEST_RELS
        )
    s_direct: list[tuple[Any, tuple[str, ...]]] = []
    t_direct: list[tuple[Any, tuple[str, ...]]] = []
    zero_arg_setup: list[Any] = []
    zero_arg_teardown: list[Any] = []
    pytest_timeout_blocking = _has_blocking_pytest_timeout_feature(cfg)
    hook_direct_ok = (not disable_direct_call) and (
        not any(has_any_direct_blocking_hook(hn) for hn in _DIRECT_CALL_BLOCKED_HOOKS)
    )
    has_custom_sessionfinish = has_any_custom_hook("pytest_sessionfinish")

    import unittest as _ut
    _base_setup_cls = getattr(_ut.TestCase.setUpClass, "__func__", None)
    _base_teardown_cls = getattr(_ut.TestCase.tearDownClass, "__func__", None)

    _BUILTIN_SESSION_FIXTURES = frozenset({
        "request",
        "pytestconfig",
        "record_testsuite_property",
        "tmp_path_factory",
        "tmpdir_factory",
    })

    def _is_stateless_anyio_fd(fname: str, fd: Any) -> bool:
        return (
            fname == "anyio_backend"
            and fd.scope == "module"
            and (getattr(fd.func, "__module__", "") or "") == "anyio.pytest_plugin"
            and not getattr(fd, "_autouse", False)
        )

    all_items = sess.items
    non_autouse_session: set[str] = set()
    fixed_port_session: set[str] = set()
    autouse_custom_session = False
    has_autouse_pkg_fixture = False
    has_autouse_mod_fixture = False
    has_autouse_cls_fixture = False
    pkg_fixtures: set[str] = set()
    mod_fixtures: set[str] = set()
    cls_fixtures: set[str] = set()
    for fname, val in raw_fmap.items():
        fds = [fd for sub in val.values() for fd in sub] if isinstance(val, dict) else val
        if fname == "anyio_backend" and bool(fds) and all(_is_stateless_anyio_fd(fname, fd) for fd in fds):
            continue
        for fd in fds:
            if fd.scope == "session":
                fmod = getattr(fd.func, "__module__", "") or ""
                if (
                    fname not in _BUILTIN_SESSION_FIXTURES
                    and not fmod.startswith("_pytest.")
                    and not _is_builtin_xdist_fixture_func(fd.func)
                ):
                    if getattr(fd, "_autouse", False):
                        autouse_custom_session = True
                    else:
                        non_autouse_session.add(fname)
                        if _is_fixed_port_session_fixture(fd):
                            fixed_port_session.add(fname)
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

    def _is_module_stateful(mod_node: Any, use_global_autouse: bool = False) -> bool:
        if mod_node is None:
            return False
        cache_key = (mod_node, use_global_autouse)
        res = mod_stateful_cache.get(cache_key)
        if res is not None:
            return res
        mobj = getattr(mod_node, "obj", None)
        stateful = (use_global_autouse and has_autouse_mod_fixture) or (
            mobj is not None
            and any(hasattr(mobj, h) for h in ("setup_module", "teardown_module", "setUpModule", "tearDownModule"))
        )
        mod_stateful_cache[cache_key] = stateful
        return stateful

    def _is_class_stateful(cls_node: Any, use_global_autouse: bool = False) -> bool:
        if cls_node is None:
            return False
        cache_key = (cls_node, use_global_autouse)
        res = cls_stateful_cache.get(cache_key)
        if res is not None:
            return res
        cobj = getattr(cls_node, "obj", None)
        stateful = use_global_autouse and has_autouse_cls_fixture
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
        cls_stateful_cache[cache_key] = stateful
        return stateful

    has_hypothesis = False
    used_custom_session_fixture = autouse_custom_session
    session_mut_cache: dict[tuple[str, frozenset[str]], bool] = {}
    direct_single = [False] * len(all_items)
    direct_plans: list[Any] = [None] * len(all_items)
    item_retry_policies: list[tuple[int, float]] = [(0, 0.0)] * len(all_items)
    item_worksteal_unsplittable = [False] * len(all_items)
    sym_units: list[tuple[str, Any, int]] = []
    pinned_w0: list[int] = []
    pinned_xdist_groups: set[str] = set()
    stateful_buckets: dict[Any, list[int]] = {}
    stateless_cls_buckets: dict[Any, list[int]] = {}
    free_std: list[int] = []
    sym_cases_total = 0
    direct_single_total = 0

    classified_items: list[
        tuple[int, Any, Any, Any, bool, bool, bool, bool, bool, str | None]
    ] = []
    promoted_session_mod_paths: set[str] = set()
    mod_cls_keys: set[tuple[str, str]] = set()
    pkg_cls_keys: set[tuple[str, str]] = set()
    pinned_cls_keys_all: set[tuple[str, str]] = set()
    stateful_cls_keys_all: set[tuple[str, str]] = set()

    for idx, it in enumerate(all_items):
        if isinstance(it, SymbolicParamAxisGroup):
            sym_cases_total += it.slice_cases
            sym_units.append(("sym", idx, it.slice_cases))
            continue

        pol = _resolve_item_retry_policy(it, eff_default_reruns, eff_default_delay)
        item_retry_policies[idx] = pol
        fn = getattr(it, "obj", None)
        if fn is not None and hasattr(fn, "is_hypothesis_test"):
            has_hypothesis = True

        cls_parent = it.getparent(Class)
        mod_parent = it.getparent(Module)
        if pol[0] == 0 and hook_direct_ok and isinstance(it, Function):
            dp = _compile_direct_item_plan(it, cfg, cls_parent, mod_parent, fm=fm)
            if dp is not None:
                direct_single[idx] = True
                direct_plans[idx] = dp
                direct_single_total += 1

        fi = getattr(it, "_fixtureinfo", None)
        name2fds = getattr(fi, "name2fixturedefs", None) if fi is not None else None
        fnames = set(getattr(it, "fixturenames", ()))
        if fi is not None:
            fnames.update(getattr(fi, "names_closure", ()))
        promoted_mutated_session = False
        if name2fds is not None:
            item_has_session = False
            item_has_pkg = False
            item_has_mod = False
            item_has_cls = False
            item_has_autouse_non_sess = False
            item_custom_session_names: set[str] = set()
            for fn_name in fnames:
                fds = name2fds.get(fn_name)
                if not fds:
                    continue
                fd = fds[-1]
                if _is_stateless_anyio_fd(fn_name, fd):
                    continue
                sc = fd.scope
                if sc == "session":
                    fmod = getattr(fd.func, "__module__", "") or ""
                    if (
                        fn_name not in _BUILTIN_SESSION_FIXTURES
                        and not fmod.startswith("_pytest.")
                        and not getattr(fd, "_autouse", False)
                        and not _is_builtin_xdist_fixture_func(fd.func)
                    ):
                        used_custom_session_fixture = True
                        item_custom_session_names.add(fn_name)
                        if _is_fixed_port_session_fixture(fd):
                            item_has_session = True
                elif sc == "package":
                    item_has_pkg = True
                    if getattr(fd, "_autouse", False):
                        item_has_autouse_non_sess = True
                elif sc == "module":
                    item_has_mod = True
                    if getattr(fd, "_autouse", False):
                        item_has_autouse_non_sess = True
                elif sc == "class":
                    item_has_cls = True
                    if getattr(fd, "_autouse", False):
                        item_has_autouse_non_sess = True
            if (
                not item_has_session
                and not item_has_mod
                and item_custom_session_names
                and _file_mutates_session_fixtures(
                    it.path, item_custom_session_names, session_mut_cache
                )
            ):
                item_has_mod = True
                promoted_mutated_session = True
            use_global_autouse = False
        else:
            item_custom_session_names = (fnames & non_autouse_session) if non_autouse_session else set()
            if item_custom_session_names:
                used_custom_session_fixture = True
            item_has_session = bool(fixed_port_session and (fnames & fixed_port_session))
            item_has_pkg = bool(has_autouse_pkg_fixture or (fnames & pkg_fixtures))
            promoted_mutated_session = (
                not item_has_session
                and bool(item_custom_session_names)
                and _file_mutates_session_fixtures(
                    it.path, item_custom_session_names, session_mut_cache
                )
            )
            item_has_mod = bool(fnames & mod_fixtures) or promoted_mutated_session
            item_has_cls = bool(fnames & cls_fixtures)
            item_has_autouse_non_sess = bool(
                has_autouse_pkg_fixture or has_autouse_mod_fixture or has_autouse_cls_fixture
            )
            use_global_autouse = True

        xg_name = _xdist_group_name(it)
        path_str = str(it.path)
        if promoted_mutated_session:
            promoted_session_mod_paths.add(path_str)
        if cls_parent is not None:
            ck = (path_str, cls_parent.nodeid)
            if item_has_session:
                pinned_cls_keys_all.add(ck)
            if item_has_pkg:
                pkg_cls_keys.add(ck)
            if item_has_mod or _is_module_stateful(mod_parent, use_global_autouse):
                mod_cls_keys.add(ck)
            if item_has_cls or _is_class_stateful(cls_parent, use_global_autouse):
                stateful_cls_keys_all.add(ck)
        classified_items.append((
            idx,
            it,
            cls_parent,
            mod_parent,
            item_has_session,
            item_has_pkg,
            item_has_mod,
            item_has_cls,
            use_global_autouse,
            xg_name,
            promoted_mutated_session,
            item_has_autouse_non_sess,
        ))

    raw_locked_rel_set: set[str] = {
        _normalize_rel_posix(p, root_real)
        for p in (stateful_order_locked_files or ())
    }
    shard_n_early = shard[1] if shard is not None else 1
    unlock_for_worksteal = (
        eff_dist in ("worksteal", "load")
        and randomly_seed is None
        and shard_n_early == 1
        and not mutating_inline_snapshot
        and not (syrupy_loaded and snapshot_update)
    )
    locked_rel_set: set[str] = set() if unlock_for_worksteal else raw_locked_rel_set
    pinned_stateful_cls_keys = pinned_cls_keys_all & stateful_cls_keys_all
    for (
        idx,
        it,
        cls_parent,
        mod_parent,
        item_has_session,
        item_has_pkg,
        item_has_mod,
        item_has_cls,
        use_global_autouse,
        xg_name,
        item_mutates_session,
        item_has_autouse_non_sess,
    ) in classified_items:
        path_str = str(it.path)
        if cls_parent is not None:
            ck = (path_str, cls_parent.nodeid)
            if ck in pinned_stateful_cls_keys:
                item_has_session = True
            if ck in pkg_cls_keys:
                item_has_pkg = True
            if ck in mod_cls_keys:
                item_has_mod = True
        if path_str in promoted_session_mod_paths:
            item_has_mod = True
            item_mutates_session = True
        item_worksteal_unsplittable[idx] = bool(
            item_has_pkg
            or item_has_mod
            or item_has_cls
            or item_mutates_session
            or item_has_autouse_non_sess
            or _is_module_stateful(mod_parent, use_global_autouse)
            or (cls_parent is not None and _is_class_stateful(cls_parent, use_global_autouse))
        )

        if item_has_session:
            used_custom_session_fixture = True
            pinned_w0.append(idx)
            if xg_name is not None:
                pinned_xdist_groups.add(xg_name)
        elif xg_name is not None:
            stateful_buckets.setdefault(("xdist_group", xg_name), []).append(idx)
        elif item_has_pkg:
            scope_key = ("pkg", str(it.path.parent))
            stateful_buckets.setdefault(scope_key, []).append(idx)
        elif (
            item_has_mod
            or _is_module_stateful(mod_parent, use_global_autouse)
            or _normalize_rel_posix(path_str, root_real) in locked_rel_set
        ):
            scope_key = ("mod", path_str)
            stateful_buckets.setdefault(scope_key, []).append(idx)
        elif item_has_cls or (cls_parent is not None and _is_class_stateful(cls_parent, use_global_autouse)):
            scope_key = ("cls", path_str, cls_parent.nodeid if cls_parent is not None else "")
            stateful_buckets.setdefault(scope_key, []).append(idx)
        elif cls_parent is not None:
            if eff_dist == "loadscope":
                # Keep every unpinned class together as an indivisible unit under `loadscope`.
                scope_key = ("cls", path_str, cls_parent.nodeid)
                stateful_buckets.setdefault(scope_key, []).append(idx)
            else:
                scope_key = ("free_cls", path_str, cls_parent.nodeid)
                stateless_cls_buckets.setdefault(scope_key, []).append(idx)
        else:
            free_std.append(idx)

    if pinned_w0 and pinned_xdist_groups:
        # Propagate worker-0 pinning across the entire xdist_group to preserve group affinity.
        for xg_name in pinned_xdist_groups:
            extra_idxs = stateful_buckets.pop(("xdist_group", xg_name), None)
            if extra_idxs:
                pinned_w0.extend(extra_idxs)
        pinned_w0.sort()
    if pinned_w0 and eff_dist == "loadscope":
        # Propagate worker-0 pinning across entire class/module loadscope units.
        pinned_cls_keys: set[tuple[str, str, str]] = set()
        pinned_mod_keys: set[tuple[str, str]] = set()
        for idx in pinned_w0:
            it_p = all_items[idx]
            cp = it_p.getparent(Class)
            if cp is not None:
                pinned_cls_keys.add(("cls", str(it_p.path), cp.nodeid))
            else:
                pinned_mod_keys.add(("mod", str(it_p.path)))
        for key in list(stateful_buckets.keys()):
            if (key[0] == "cls" and key in pinned_cls_keys) or (key[0] == "mod" and key in pinned_mod_keys):
                pinned_w0.extend(stateful_buckets.pop(key))
        for key in list(stateless_cls_buckets.keys()):
            if ("cls", key[1], key[2]) in pinned_cls_keys:
                pinned_w0.extend(stateless_cls_buckets.pop(key))
        if pinned_mod_keys and free_std:
            keep_free: list[int] = []
            for idx in free_std:
                it_p = all_items[idx]
                if ("mod", str(it_p.path)) in pinned_mod_keys:
                    pinned_w0.append(idx)
                else:
                    keep_free.append(idx)
            free_std = keep_free
        pinned_w0 = sorted(set(pinned_w0))

    # Stateless class & dominant-module scope-safe tail-skew splitting.
    # When sharding (`shard_n > 1`) or seeding (`randomly_seed is not None`), keep
    # scope buckets and per-file buckets atomic so shards form an exact partition
    # independent of `n_workers` and locked files keep declaration order.
    shard_m = shard[0] if shard is not None else 1
    shard_n = shard[1] if shard is not None else 1
    w_eff = 1 if eff_dist == "no" else max(1, n_workers)
    use_fine_lpt = (
        w_eff > 1
        and shard_n == 1
        and randomly_seed is None
        and not mutating_inline_snapshot
        and not (syrupy_loaded and snapshot_update)
        and eff_dist not in ("loadfile", "loadscope", "no")
    )
    if use_fine_lpt and eff_dist in ("worksteal", "load"):
        distinct_buckets = (
            (1 if pinned_w0 else 0)
            + len(stateful_buckets)
            + len(stateless_cls_buckets)
            + len({all_items[i].path for i in free_std})
            + len(sym_units)
        )
        if distinct_buckets < w_eff:
            # Explicit `--dist=worksteal`/`--dist=load` splits dominant xdist_group buckets across idle workers.
            for sk in list(stateful_buckets.keys()):
                if sk[0] == "xdist_group":
                    idxs = stateful_buckets[sk]
                    if len(idxs) > 1 and not any(item_worksteal_unsplittable[i] for i in idxs):
                        stateless_cls_buckets[("worksteal_xgroup", sk[1])] = stateful_buckets.pop(sk)
    std_total = sum(len(v) for v in stateful_buckets.values()) + sum(len(v) for v in stateless_cls_buckets.values()) + len(free_std)
    dominant_thresh = (
        max(6, min(20, max(1, std_total // (4 * w_eff))))
        if use_fine_lpt
        else max(24, min(64, max(1, std_total // (3 * w_eff))))
    )

    durations: dict[str, float] = {}
    file_counts: dict[str, int] = {}
    item_paths_rel: list[str] = []
    item_is_async: list[bool] = []
    item_nodeids: list[str] = []
    item_xgroups: list[str | None] = []
    hermetic_async_set: frozenset[str] = _norm_hermetic_paths(hermetic_async_files)
    eff_async_io_conc = max(1, int(async_io_concurrency or 1))
    if shard_n > 1 or use_fine_lpt:
        durations = _load_unit_durations(root)
        item_paths_rel = [_normalize_rel_posix(str(it.path), root_real) for it in all_items]
        item_is_async = [
            inspect.iscoroutinefunction(getattr(it, "obj", None))
            or inspect.iscoroutinefunction(
                getattr(getattr(it, "obj", None), "__func__", None)
            )
            for it in all_items
        ]
        item_nodeids = [it.nodeid for it in all_items]
        item_xgroups = [_xdist_group_name(it) for it in all_items]
        for rel_it in item_paths_rel:
            file_counts[rel_it] = file_counts.get(rel_it, 0) + 1

    def _est_std_ms(idxs: list[int]) -> float:
        w_val = 0.0
        for idx_i in idxs:
            rel_it = item_paths_rel[idx_i]
            dur = durations.get(rel_it)
            if dur is not None and dur > 0.0:
                w_val += dur / max(1, file_counts.get(rel_it, 1))
            else:
                w_val += (
                    25.0
                    if item_is_async[idx_i]
                    else max(1.0, 20.0 / math.sqrt(max(1, file_counts.get(rel_it, 1))))
                )
        return w_val

    ff_front_units: list[tuple[str, Any]] = []
    if ff_active and lf_set and not (syrupy_loaded and snapshot_update) and not mutating_inline_snapshot:
        if pinned_w0:
            pinned_lf = [
                i for i in pinned_w0
                if _item_in_lf(all_items[i])
                and _normalize_rel_posix(str(all_items[i].path), root_real) not in locked_rel_set
            ]
            if pinned_lf:
                pinned_lf_set = set(pinned_lf)
                pinned_w0 = pinned_lf + [i for i in pinned_w0 if i not in pinned_lf_set]

        ff_stateful_units: list[list[int]] = []
        kept_stateful: dict[Any, list[int]] = {}
        for sk, idxs in stateful_buckets.items():
            if any(_item_in_lf(all_items[i]) for i in idxs):
                has_locked = any(
                    _normalize_rel_posix(str(all_items[i].path), root_real) in locked_rel_set
                    for i in idxs
                )
                if has_locked:
                    ff_stateful_units.append(list(idxs))
                else:
                    ff_stateful_units.append(
                        [i for i in idxs if _item_in_lf(all_items[i])]
                        + [i for i in idxs if not _item_in_lf(all_items[i])]
                    )
            else:
                kept_stateful[sk] = idxs
        stateful_buckets = kept_stateful

        ff_pulled: list[int] = []
        kept_stateless: dict[Any, list[int]] = {}
        for sk, idxs in stateless_cls_buckets.items():
            has_locked = eff_dist == "loadscope" or any(
                _normalize_rel_posix(str(all_items[i].path), root_real) in locked_rel_set
                for i in idxs
            )
            if has_locked:
                if any(_item_in_lf(all_items[i]) for i in idxs):
                    ff_stateful_units.append(list(idxs))
                else:
                    kept_stateless[sk] = idxs
            else:
                rem: list[int] = []
                for i in idxs:
                    if _item_in_lf(all_items[i]):
                        ff_pulled.append(i)
                    else:
                        rem.append(i)
                if rem:
                    kept_stateless[sk] = rem
        stateless_cls_buckets = kept_stateless

        free_by_file_tmp: dict[Any, list[int]] = {}
        for i in free_std:
            free_by_file_tmp.setdefault(all_items[i].path, []).append(i)
        new_free_std: list[int] = []
        for fpath, f_idxs in free_by_file_tmp.items():
            is_locked_file = (
                eff_dist == "loadscope"
                or _normalize_rel_posix(str(fpath), root_real) in locked_rel_set
            )
            if is_locked_file:
                if any(_item_in_lf(all_items[i]) for i in f_idxs):
                    ff_stateful_units.append(list(f_idxs))
                else:
                    new_free_std.extend(f_idxs)
            else:
                for i in f_idxs:
                    if _item_in_lf(all_items[i]):
                        ff_pulled.append(i)
                    else:
                        new_free_std.append(i)
        free_std = new_free_std

        if ff_pulled:
            csz = max(1, min(16, (len(ff_pulled) + w_eff - 1) // w_eff))
            for pos_f in range(0, len(ff_pulled), csz):
                ff_front_units.append(("std", ff_pulled[pos_f : pos_f + csz]))
        for b_idxs in ff_stateful_units:
            ff_front_units.append(("std", b_idxs))

    lpt_repartition_ctx: dict[str, Any] | None = None
    durations_mtime_ns = 0
    tagged_units: list[tuple[str, Any, bool]] = []
    if syrupy_loaded and snapshot_update:
        # Group by parent directory so tests sharing `<dir>/__snapshots__/*.ambr` stay on one worker.
        pinned_dirs = {str(Path(all_items[i].path).parent) for i in pinned_w0}
        by_dir: dict[str, list[int]] = {}
        new_pinned: list[int] = []
        for idx, it in enumerate(all_items):
            dstr = str(Path(it.path).parent)
            if dstr in pinned_dirs:
                new_pinned.append(idx)
            else:
                by_dir.setdefault(dstr, []).append(idx)
        pinned_w0 = new_pinned
        dir_items = list(by_dir.values())
        if ff_active and lf_set:
            dir_items.sort(key=lambda idxs: 0 if any(_item_in_lf(all_items[i]) for i in idxs) else 1)
        for d_idxs in dir_items:
            tagged_units.append(("std", d_idxs, True))
    elif mutating_inline_snapshot or eff_dist == "loadfile":
        # Keep every test in a file on one worker for inline-snapshot safety or `--dist=loadfile`.
        pinned_paths = {str(all_items[i].path) for i in pinned_w0}
        by_file: dict[str, list[int]] = {}
        new_pinned = []
        for idx, it in enumerate(all_items):
            pstr = str(it.path)
            if pstr in pinned_paths:
                new_pinned.append(idx)
            else:
                by_file.setdefault(pstr, []).append(idx)
        pinned_w0 = new_pinned
        file_items = list(by_file.values())
        if ff_active and lf_set:
            file_items.sort(key=lambda idxs: 0 if any(_item_in_lf(all_items[i]) for i in idxs) else 1)
        for f_idxs in file_items:
            tagged_units.append(("std", f_idxs, True))
    elif use_fine_lpt:
        free_by_file: dict[Any, list[int]] = {}
        for idx in free_std:
            free_by_file.setdefault(all_items[idx].path, []).append(idx)
        stateful_buckets_list = [list(v) for v in stateful_buckets.values()]
        stateless_cls_list = [list(v) for v in stateless_cls_buckets.values()]
        free_by_file_list = [list(v) for v in free_by_file.values()]
        lpt_repartition_ctx = {
            "item_paths_rel": item_paths_rel,
            "file_counts": file_counts,
            "item_is_async": item_is_async,
            "locked_rel_set": locked_rel_set,
            "stateful_buckets_list": stateful_buckets_list,
            "stateless_cls_list": stateless_cls_list,
            "free_by_file_list": free_by_file_list,
            "sym_units": list(sym_units),
            "w_eff": w_eff,
            "dominant_thresh": dominant_thresh,
            "front_units": ff_front_units,
            "item_nodeids": item_nodeids,
            "item_xgroups": item_xgroups,
            "hermetic_async_set": hermetic_async_set,
            "async_io_concurrency": eff_async_io_conc,
        }
        units, durations_mtime_ns = _partition_fine_lpt_units(
            root=root,
            item_paths_rel=item_paths_rel,
            file_counts=file_counts,
            item_is_async=item_is_async,
            locked_rel_set=locked_rel_set,
            stateful_buckets_list=stateful_buckets_list,
            stateless_cls_list=stateless_cls_list,
            free_by_file_list=free_by_file_list,
            sym_units=sym_units,
            w_eff=w_eff,
            dominant_thresh=dominant_thresh,
            front_units=ff_front_units,
            item_nodeids=item_nodeids,
            item_xgroups=item_xgroups,
            hermetic_async_set=hermetic_async_set,
            async_io_concurrency=eff_async_io_conc,
        )
    else:
        for _, idxs in stateful_buckets.items():
            tagged_units.append(("std", list(idxs), True))

        for _, idxs in stateless_cls_buckets.items():
            tagged_units.append(("std", list(idxs), False))

        free_by_file = {}
        for idx in free_std:
            free_by_file.setdefault(all_items[idx].path, []).append(idx)
        if shard_n > 1 or randomly_seed is not None or eff_dist == "loadscope" or len(free_by_file) >= 2 * w_eff:
            for _, f_idxs in free_by_file.items():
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

        if w_eff > 1:
            tagged_units.sort(key=lambda u: len(u[1]), reverse=True)
            for _, idx, _ in sorted(sym_units, key=lambda x: -x[2]):
                tagged_units.append(("sym", idx, False))
        elif shard_n <= 1 and randomly_seed is None:
            merged_std = sorted(
                idx
                for ukind, upayload, _ in tagged_units
                if ukind == "std"
                for idx in upayload
            )
            ordered_units: list[tuple[str, Any, bool]] = []
            sym_sorted = sorted(sym_units, key=lambda x: x[1])
            s_pos = 0
            cur_std: list[int] = []
            for idx in merged_std:
                while s_pos < len(sym_sorted) and sym_sorted[s_pos][1] < idx:
                    if cur_std:
                        ordered_units.append(("std", cur_std, False))
                        cur_std = []
                    ordered_units.append(("sym", sym_sorted[s_pos][1], False))
                    s_pos += 1
                cur_std.append(idx)
            if cur_std:
                ordered_units.append(("std", cur_std, False))
            while s_pos < len(sym_sorted):
                ordered_units.append(("sym", sym_sorted[s_pos][1], False))
                s_pos += 1
            tagged_units = ordered_units
        else:
            for _, idx, _ in sym_units:
                tagged_units.append(("sym", idx, False))
            tagged_units.sort(key=lambda u: u[1][0] if u[0] == "std" else u[1])
        if ff_front_units:
            tagged_units = [(uk, up, True) for uk, up in ff_front_units] + tagged_units

    if shard_n > 1:
        shard_groups: list[tuple[float, str, str, Any, bool]] = []
        if pinned_w0:
            p_gid = "pinned_w0:" + "|".join(sorted(all_items[i].nodeid for i in pinned_w0))
            shard_groups.append((_est_std_ms(pinned_w0), p_gid, "pinned_w0", pinned_w0, True))
        for ukind, upayload, is_sf in tagged_units:
            if ukind == "sym":
                vc = all_items[upayload]
                rel_vc = item_paths_rel[upayload]
                dur = durations.get(rel_vc)
                w_val = dur if (dur is not None and dur > 0.0) else float(max(1, vc.slice_cases))
                gid = "sym:" + vc.nodeid
            else:
                w_val = _est_std_ms(upayload)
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
        shuffled_units: list[tuple[str, Any, bool]] = []
        front_kept: list[tuple[str, Any, bool]] = []
        n_ff_front = len(ff_front_units) if ff_front_units else 0
        for pos_u, (ukind, upayload, is_sf) in enumerate(tagged_units):
            if ukind == "std" and not is_sf:
                has_locked = any(
                    _normalize_rel_posix(str(all_items[i].path), root_real) in locked_rel_set
                    for i in upayload
                )
                if not has_locked:
                    new_idxs = list(upayload)
                    rng.shuffle(new_idxs)
                    upayload = new_idxs
            if pos_u < n_ff_front:
                front_kept.append((ukind, upayload, is_sf))
            else:
                shuffled_units.append((ukind, upayload, is_sf))
        rng.shuffle(shuffled_units)
        tagged_units = front_kept + shuffled_units

    if lpt_repartition_ctx is None:
        units = [(ukind, upayload) for ukind, upayload, _ in tagged_units]

    has_any_retry = any(r > 0 for r, _ in item_retry_policies)
    cap_workers_one = bool((syrupy_loaded and snapshot_warn_unused) or eff_dist == "no")
    serialize_syrupy_update = bool(syrupy_loaded and snapshot_update)

    can_reuse_subinterp_plan = (
        hook_direct_ok
        and not has_custom_sessionfinish
        and not mutating_inline_snapshot
        and not snapshot_update
        and not cap_workers_one
        and not has_any_retry
        and not used_custom_session_fixture
        and not pinned_w0
        and shard_n == 1
        and randomly_seed is None
        and not disable_direct_call
        and not basetemp
    )

    has_conftest_report_header = _has_conftest_hook(cfg, "pytest_report_header", root_real)
    has_conftest_terminal_summary = _has_conftest_hook(cfg, "pytest_terminal_summary", root_real)
    report_header_lines = (
        _collect_report_header_lines(cfg, root_real) if has_conftest_report_header else []
    )

    replay_allow_pure_binaries = _load_replay_allow_pure_binaries(root) if replay_record else ()

    return {
        "collection_failed": False,
        "cfg": cfg,
        "sess": sess,
        "parent_base": parent_base,
        "all_items": all_items,
        "units": units,
        "pinned_w0": pinned_w0,
        "direct_single": direct_single,
        "direct_plans": direct_plans,
        "eff_maxfail": eff_maxfail,
        "eff_dist": eff_dist,
        "item_retry_policies": item_retry_policies,
        "compiled_only_rerun": compiled_only_rerun,
        "syrupy_loaded": syrupy_loaded,
        "cap_workers_one": cap_workers_one,
        "s_direct": s_direct,
        "t_direct": t_direct,
        "zero_arg_setup": zero_arg_setup,
        "zero_arg_teardown": zero_arg_teardown,
        "base_direct_warn_filters": _compile_base_warning_filters(cfg),
        "has_hypothesis": has_hypothesis,
        "hyp_plugin_loaded": bool(cfg.pluginmanager.hasplugin("hypothesispytest")),
        "has_custom_sessionfinish": has_custom_sessionfinish or mutating_inline_snapshot or serialize_syrupy_update,
        "has_custom_runtestloop": bool(custom_runtestloop_impls),
        "rtl_wrapper_finishers": rtl_wrapper_finishers,
        "has_conftest_report_header": has_conftest_report_header,
        "has_conftest_terminal_summary": has_conftest_terminal_summary,
        "report_header_lines": report_header_lines,
        "mutating_inline_snapshot": mutating_inline_snapshot,
        "can_reuse_subinterp_plan": can_reuse_subinterp_plan,
        "collect_ms": collect_ms,
        "collect_skipped": collect_skipped_box[0],
        "collect_skipped_cases": collect_skipped_cases,
        "sym_cases": sym_cases_total,
        "direct_cases": sym_cases_total + direct_single_total,
        "total_cases": len(all_items) - len(sym_units) + sym_cases_total,
        "SymbolicParamAxisGroup": SymbolicParamAxisGroup,
        "collected_test_files": sorted(_COLLECTED_TEST_RELS),
        "import_cov": {k: set(v) for k, v in import_cov.items()},
        "import_branches": {k: set(v) for k, v in import_branches.items()},
        "collection_symbols": sorted([a, b] for (a, b) in collection_symbols),
        "collection_data_files": dict(collection_data_files),
        "_lpt_repartition_ctx": lpt_repartition_ctx,
        "_durations_mtime_ns": durations_mtime_ns,
        "extra_cli_args": list(extra_cli_args or ()),
        "randomly_seed": randomly_seed,
        "async_io_concurrency": eff_async_io_conc,
        "hermetic_async_files": sorted(hermetic_async_set),
        "cov_context": cov_context,
        "replay_allow_pure_binaries": replay_allow_pure_binaries,
    }


def _run_symbolic_group(
    vc: Any,
    s_call: Any,
    t_call: Any,
    root_real: str = "",
    llm: bool = False,
    llm_full_tb: bool = False,
    capture_locals: bool = False,
    should_abort_fn: Any = None,
    on_fail_fn: Any = None,
    prev_lastfailed_set: set[str] | None = None,
    cleared_out: set[str] | None = None,
    rel_vc: str = "",
    item_hit_project: list[bool] | None = None,
    test_cases_out: list[dict[str, Any]] | None = None,
    devnull_out: io.StringIO | None = None,
    devnull_err: io.StringIO | None = None,
    junit_log_pass: bool = False,
) -> tuple[int, int, int, list[dict[str, Any]]]:
    from _pytest.outcomes import Exit as _PytestExit, Skipped, XFailed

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
    check_abort = should_abort_fn is not None or on_fail_fn is not None
    aborted = False
    track_cleared = bool(prev_lastfailed_set) and cleared_out is not None
    if track_cleared and prev_lastfailed_set is not None and cleared_out is not None:
        eff_rel = rel_vc or (_normalize_rel_posix(str(vc.path), root_real) if root_real else "")
        if eff_rel and eff_rel in prev_lastfailed_set:
            cleared_out.add(eff_rel)

    ax_ids = vc.axes_ids
    o_lo = vc.outer_lo

    def _format_idx_label(idx_tuple: tuple[int, ...]) -> str:
        return "-".join(ax_ids[a][i] for a, i in enumerate(idx_tuple))

    def _clear_label(idx_tuple: tuple[int, ...]) -> None:
        if prev_lastfailed_set is not None and cleared_out is not None:
            nid = f"{vc.parent.nodeid}::{fn.__name__}[{_format_idx_label(idx_tuple)}]"
            if nid in prev_lastfailed_set:
                cleared_out.add(nid)

    base_warn_filters: list[Any] | None = None

    def _reset_hit() -> None:
        if item_hit_project is not None:
            item_hit_project[0] = False
        if base_warn_filters is not None and warnings.filters != base_warn_filters:
            warnings.filters[:] = base_warn_filters
            warnings._filters_mutated()

    vc_cfg = getattr(vc, "config", None)
    sym_warn_ctx = _configured_warnings_context(vc_cfg, item=vc)
    sym_t_sec, sym_t_method, _ = _resolve_item_timeout(vc, vc_cfg)
    sym_use_thread_to = sym_t_sec is not None and sym_t_sec > 0.0 and not _can_use_signal_timeout(sym_t_method)

    def _run_sym_call(invoke_fn: Any) -> None:
        if sym_use_thread_to and sym_t_sec is not None:
            _call_with_timeout(sym_t_sec, sym_t_method, invoke_fn, display_sec=sym_t_sec)
        elif sym_t_sec is not None and sym_t_sec > 0.0:
            with _item_timeout_guard(sym_t_sec, sym_t_method):
                invoke_fn()
        else:
            invoke_fn()

    def _check_ret(res: Any, idx_tuple: tuple[int, ...]) -> None:
        if res is not None:
            _warn_if_return_not_none(res, f"{vc.parent.nodeid}::{fn.__name__}[{_format_idx_label(idx_tuple)}]")

    def rec_fail(idx_tuple: tuple[int, ...], exc: BaseException, stage: str = "call") -> dict[str, Any]:
        nonlocal aborted
        if type(exc) is KeyboardInterrupt or isinstance(exc, _PytestExit):
            raise exc
        tb = exc.__traceback__
        extra_secrets = _collect_tb_secret_values(tb, root_real) if root_real else set()
        if llm and not llm_full_tb and root_real:
            longrepr = _format_llm_traceback(type(exc), exc, tb, root_real)
        else:
            longrepr = "".join(traceback.format_exception(type(exc), exc, tb))
        hit_proj = bool((item_hit_project and item_hit_project[0]) or (root_real and _tb_hits_project_code(tb, root_real)))
        entry: dict[str, Any] = {
            "node_id": f"{vc.parent.nodeid}::{fn.__name__}[{_format_idx_label(idx_tuple)}]",
            "duration_ms": 0.0,
            "stage": stage,
            "exc_type": type(exc).__name__,
            "hit_project_code": hit_proj,
            "longrepr": longrepr,
        }
        if root_real and _is_first_party_missing_symbol(type(exc), exc, longrepr, root_real):
            entry["first_party_missing_symbol"] = True
        if capture_locals and root_real:
            entry["locals"] = _extract_tb_locals(tb, root_real, secret_sink=extra_secrets)
        _scrub_failure_entry(entry, extra_secrets)
        fails.append(entry)
        if on_fail_fn is not None and on_fail_fn(1):
            aborted = True
        return entry

    with sym_warn_ctx:
        base_warn_filters = list(warnings.filters)
        if test_cases_out is None and anames is None and n_axes == 1:
            m0 = am[0]
            if c_cls is None and not m0:
                for i0_rel, v0 in enumerate(ax0):
                    if check_abort and should_abort_fn is not None and should_abort_fn():
                        break
                    _reset_hit()
                    try:
                        def _inv() -> None:
                            if s_call is not None:
                                s_call()
                            _res = fn(v0)
                            if _res is not None:
                                _check_ret(_res, (o_lo + i0_rel,))
                        _run_sym_call(_inv)
                        passed += 1
                        if track_cleared:
                            _clear_label((o_lo + i0_rel,))
                    except Skipped:
                        skipped += 1
                        if track_cleared:
                            _clear_label((o_lo + i0_rel,))
                    except XFailed:
                        xfailed += 1
                        if track_cleared:
                            _clear_label((o_lo + i0_rel,))
                    except BaseException as exc:
                        rec_fail((o_lo + i0_rel,), exc)
                    finally:
                        if t_call is not None:
                            t_call()
                    if aborted:
                        break
            elif c_cls is None and m0:
                for i0_rel, v0 in enumerate(ax0):
                    if check_abort and should_abort_fn is not None and should_abort_fn():
                        break
                    _reset_hit()
                    try:
                        def _inv() -> None:
                            if s_call is not None:
                                s_call()
                            _res = fn(*v0)
                            if _res is not None:
                                _check_ret(_res, (o_lo + i0_rel,))
                        _run_sym_call(_inv)
                        passed += 1
                        if track_cleared:
                            _clear_label((o_lo + i0_rel,))
                    except Skipped:
                        skipped += 1
                        if track_cleared:
                            _clear_label((o_lo + i0_rel,))
                    except XFailed:
                        xfailed += 1
                        if track_cleared:
                            _clear_label((o_lo + i0_rel,))
                    except BaseException as exc:
                        rec_fail((o_lo + i0_rel,), exc)
                    finally:
                        if t_call is not None:
                            t_call()
                    if aborted:
                        break
            elif c_cls is not None and not m0:
                for i0_rel, v0 in enumerate(ax0):
                    if check_abort and should_abort_fn is not None and should_abort_fn():
                        break
                    _reset_hit()
                    try:
                        def _inv() -> None:
                            if s_call is not None:
                                s_call()
                            _res = fn(c_cls(), v0)
                            if _res is not None:
                                _check_ret(_res, (o_lo + i0_rel,))
                        _run_sym_call(_inv)
                        passed += 1
                        if track_cleared:
                            _clear_label((o_lo + i0_rel,))
                    except Skipped:
                        skipped += 1
                        if track_cleared:
                            _clear_label((o_lo + i0_rel,))
                    except XFailed:
                        xfailed += 1
                        if track_cleared:
                            _clear_label((o_lo + i0_rel,))
                    except BaseException as exc:
                        rec_fail((o_lo + i0_rel,), exc)
                    finally:
                        if t_call is not None:
                            t_call()
                    if aborted:
                        break
            else:
                for i0_rel, v0 in enumerate(ax0):
                    if check_abort and should_abort_fn is not None and should_abort_fn():
                        break
                    _reset_hit()
                    try:
                        def _inv() -> None:
                            if s_call is not None:
                                s_call()
                            _res = fn(c_cls(), *v0)
                            if _res is not None:
                                _check_ret(_res, (o_lo + i0_rel,))
                        _run_sym_call(_inv)
                        passed += 1
                        if track_cleared:
                            _clear_label((o_lo + i0_rel,))
                    except Skipped:
                        skipped += 1
                        if track_cleared:
                            _clear_label((o_lo + i0_rel,))
                    except XFailed:
                        xfailed += 1
                        if track_cleared:
                            _clear_label((o_lo + i0_rel,))
                    except BaseException as exc:
                        rec_fail((o_lo + i0_rel,), exc)
                    finally:
                        if t_call is not None:
                            t_call()
                    if aborted:
                        break
        elif test_cases_out is None and anames is None and n_axes == 2:
            ax1 = axes[1]
            m0, m1 = am[0], am[1]
            if c_cls is None and not m0 and not m1:
                for i0_rel, v0 in enumerate(ax0):
                    if aborted:
                        break
                    g0 = o_lo + i0_rel
                    for i1, v1 in enumerate(ax1):
                        if check_abort and should_abort_fn is not None and should_abort_fn():
                            aborted = True
                            break
                        _reset_hit()
                        try:
                            def _inv() -> None:
                                if s_call is not None:
                                    s_call()
                                _res = fn(v0, v1)
                                if _res is not None:
                                    _check_ret(_res, (g0, i1))
                            _run_sym_call(_inv)
                            passed += 1
                            if track_cleared:
                                _clear_label((g0, i1))
                        except Skipped:
                            skipped += 1
                            if track_cleared:
                                _clear_label((g0, i1))
                        except XFailed:
                            xfailed += 1
                            if track_cleared:
                                _clear_label((g0, i1))
                        except BaseException as exc:
                            rec_fail((g0, i1), exc)
                        finally:
                            if t_call is not None:
                                t_call()
                        if aborted:
                            break
            elif c_cls is not None and not m0 and not m1:
                for i0_rel, v0 in enumerate(ax0):
                    if aborted:
                        break
                    g0 = o_lo + i0_rel
                    for i1, v1 in enumerate(ax1):
                        if check_abort and should_abort_fn is not None and should_abort_fn():
                            aborted = True
                            break
                        _reset_hit()
                        try:
                            def _inv() -> None:
                                if s_call is not None:
                                    s_call()
                                _res = fn(c_cls(), v0, v1)
                                if _res is not None:
                                    _check_ret(_res, (g0, i1))
                            _run_sym_call(_inv)
                            passed += 1
                            if track_cleared:
                                _clear_label((g0, i1))
                        except Skipped:
                            skipped += 1
                            if track_cleared:
                                _clear_label((g0, i1))
                        except XFailed:
                            xfailed += 1
                            if track_cleared:
                                _clear_label((g0, i1))
                        except BaseException as exc:
                            rec_fail((g0, i1), exc)
                        finally:
                            if t_call is not None:
                                t_call()
                        if aborted:
                            break
            else:
                for i0_rel, v0 in enumerate(ax0):
                    if aborted:
                        break
                    g0 = o_lo + i0_rel
                    t0_part = tuple(v0) if m0 else (v0,)
                    for i1, v1 in enumerate(ax1):
                        if check_abort and should_abort_fn is not None and should_abort_fn():
                            aborted = True
                            break
                        args = t0_part + (tuple(v1) if m1 else (v1,))
                        _reset_hit()
                        try:
                            def _inv() -> None:
                                if s_call is not None:
                                    s_call()
                                if c_cls is not None:
                                    _res = fn(c_cls(), *args)
                                else:
                                    _res = fn(*args)
                                if _res is not None:
                                    _check_ret(_res, (g0, i1))
                            _run_sym_call(_inv)
                            passed += 1
                            if track_cleared:
                                _clear_label((g0, i1))
                        except Skipped:
                            skipped += 1
                            if track_cleared:
                                _clear_label((g0, i1))
                        except XFailed:
                            xfailed += 1
                            if track_cleared:
                                _clear_label((g0, i1))
                        except BaseException as exc:
                            rec_fail((g0, i1), exc)
                        finally:
                            if t_call is not None:
                                t_call()
                        if aborted:
                            break
        else:
            sub_axes = [ax0] + axes[1:]
            parent_nid = vc.parent.nodeid
            tc_file_rel = ""
            tc_classname = ""
            tc_base_name = fn.__name__
            if test_cases_out is not None:
                tc_file_rel, tc_classname, _ = _split_nodeid_for_junit(
                    f"{parent_nid}::{tc_base_name}",
                    str(vc.path),
                    root_real,
                )
            for idx_prod in itertools.product(*(range(len(a)) for a in sub_axes)):
                if check_abort and should_abort_fn is not None and should_abort_fn():
                    break
                global_idxs = (o_lo + idx_prod[0], *idx_prod[1:])
                flat: list[Any] = []
                for idx_a, pos_a in enumerate(idx_prod):
                    val = sub_axes[idx_a][pos_a]
                    if am[idx_a]:
                        flat.extend(val)
                    else:
                        flat.append(val)
                _reset_hit()
                if test_cases_out is not None:
                    _reset_capture_bufs(devnull_out, devnull_err)
                t_case0 = time.perf_counter() if test_cases_out is not None else 0.0
                case_outcome = "passed"
                case_fail_entry: dict[str, Any] | None = None
                case_skip_msg = ""
                case_exc_short = ""
                try:
                    def _inv() -> None:
                        if s_call is not None:
                            s_call()
                        if anames is None:
                            if c_cls is not None:
                                _res = fn(c_cls(), *flat)
                            else:
                                _res = fn(*flat)
                        else:
                            kw = dict(zip(anames, flat))
                            if c_cls is not None:
                                _res = getattr(c_cls(), fn.__name__)(**kw)
                            else:
                                _res = fn(**kw)
                        if _res is not None:
                            _check_ret(_res, global_idxs)
                    _run_sym_call(_inv)
                    passed += 1
                    if track_cleared:
                        _clear_label(global_idxs)
                except Skipped as sk_exc:
                    skipped += 1
                    case_outcome = "skipped"
                    case_skip_msg = str(getattr(sk_exc, "msg", None) or sk_exc or "")
                    if track_cleared:
                        _clear_label(global_idxs)
                except XFailed as xf_exc:
                    xfailed += 1
                    case_outcome = "xfailed"
                    case_skip_msg = str(getattr(xf_exc, "msg", None) or xf_exc or "").removeprefix("reason: ")
                    if track_cleared:
                        _clear_label(global_idxs)
                except _PytestExit:
                    raise
                except BaseException as exc:
                    if type(exc) is KeyboardInterrupt:
                        raise
                    case_outcome = "failed"
                    case_exc_short = f"{type(exc).__name__}: {exc}"
                    case_fail_entry = rec_fail(global_idxs, exc)
                finally:
                    if t_call is not None:
                        try:
                            t_call()
                        except _PytestExit:
                            raise
                        except BaseException as td_exc:
                            if type(td_exc) is KeyboardInterrupt:
                                raise
                            if case_fail_entry is None:
                                if case_outcome == "passed":
                                    passed -= 1
                                elif case_outcome == "skipped":
                                    skipped -= 1
                                elif case_outcome == "xfailed":
                                    xfailed -= 1
                                case_outcome = "failed"
                                case_exc_short = f"{type(td_exc).__name__}: {td_exc}"
                                case_fail_entry = rec_fail(global_idxs, td_exc, stage="teardown")
                if test_cases_out is not None:
                    label = _format_idx_label(global_idxs)
                    tc_name = f"{tc_base_name}[{label}]"
                    tc_nid = f"{parent_nid}::{tc_name}"
                    dur_ms = round((time.perf_counter() - t_case0) * 1000.0, 2)
                    if case_fail_entry is not None:
                        case_fail_entry["duration_ms"] = dur_ms
                    _append_direct_test_case(
                        test_cases_out,
                        tc_nid,
                        tc_file_rel,
                        tc_classname,
                        tc_name,
                        case_outcome,
                        dur_ms,
                        fail_entry=case_fail_entry,
                        skip_msg=case_skip_msg,
                        exc_short=case_exc_short,
                        devnull_out=devnull_out,
                        devnull_err=devnull_err,
                        junit_log_pass=junit_log_pass,
                    )
                    _reset_capture_bufs(devnull_out, devnull_err)
                if aborted:
                    break

    return passed, skipped, xfailed, fails


def _make_native_timeout_plugin(cfg: Any) -> Any:
    import pytest as _pt

    class _RyjinNativeTimeoutPlugin:
        _ryjin_internal_token = _INTERNAL_PLUGIN_TOKEN

        @_pt.hookimpl(hookwrapper=True, tryfirst=True)
        def pytest_runtest_protocol(self, item: Any) -> Any:
            pm = getattr(cfg, "pluginmanager", None)
            if pm is not None and (pm.hasplugin("timeout") or pm.hasplugin("pytest_timeout")):
                yield
                return
            t_sec, t_method, t_fo = _resolve_item_timeout(item, cfg)
            if t_sec is None or t_sec <= 0.0 or t_fo:
                yield
                return
            if _can_use_signal_timeout(t_method):
                with _item_timeout_guard(t_sec, t_method):
                    yield
                return
            deadline = time.monotonic() + t_sec
            item_ctx = contextvars.copy_context()
            setupstate = item.session._setupstate
            orig_ss_setup = setupstate.setup
            orig_runtest = item.runtest
            orig_ss_teardown = setupstate.teardown_exact
            timed_out = [False]

            def _wrapped_setup(target_item: Any) -> Any:
                try:
                    return _call_with_timeout(
                        deadline - time.monotonic(),
                        t_method,
                        lambda: orig_ss_setup(target_item),
                        ctx=item_ctx,
                        display_sec=t_sec,
                    )
                except TimeoutError:
                    timed_out[0] = True
                    raise

            def _wrapped_runtest() -> Any:
                try:
                    return _call_with_timeout(
                        deadline - time.monotonic(),
                        t_method,
                        orig_runtest,
                        ctx=item_ctx,
                        display_sec=t_sec,
                    )
                except TimeoutError:
                    timed_out[0] = True
                    raise

            def _wrapped_teardown(nextitem: Any) -> Any:
                rem = deadline - time.monotonic()
                if timed_out[0]:
                    try:
                        return _call_with_timeout(
                            max(0.05, min(t_sec, 0.5)),
                            t_method,
                            lambda: orig_ss_teardown(nextitem),
                            ctx=item_ctx,
                            display_sec=t_sec,
                        )
                    except TimeoutError:
                        return None
                return _call_with_timeout(
                    rem,
                    t_method,
                    lambda: orig_ss_teardown(nextitem),
                    ctx=item_ctx,
                    display_sec=t_sec,
                )

            setupstate.setup = _wrapped_setup
            item.runtest = _wrapped_runtest
            setupstate.teardown_exact = _wrapped_teardown
            try:
                yield
            finally:
                setupstate.setup = orig_ss_setup
                item.runtest = orig_runtest
                setupstate.teardown_exact = orig_ss_teardown

        @_pt.hookimpl(hookwrapper=True, tryfirst=True)
        def pytest_runtest_call(self, item: Any) -> Any:
            pm = getattr(cfg, "pluginmanager", None)
            if pm is not None and (pm.hasplugin("timeout") or pm.hasplugin("pytest_timeout")):
                yield
                return
            t_sec, t_method, t_fo = _resolve_item_timeout(item, cfg)
            if t_sec is None or t_sec <= 0.0 or not t_fo:
                yield
                return
            if _can_use_signal_timeout(t_method):
                with _item_timeout_guard(t_sec, t_method):
                    yield
                return
            orig_runtest = item.runtest

            def _wrapped_runtest() -> Any:
                return _call_with_timeout(t_sec, t_method, orig_runtest, display_sec=t_sec)

            item.runtest = _wrapped_runtest
            try:
                yield
            finally:
                item.runtest = orig_runtest

    return _RyjinNativeTimeoutPlugin()


def _record_item_duration(
    file_durations_ms: dict[str, float],
    rel_it: str,
    it: Any,
    dt_ms: float,
) -> None:
    file_durations_ms[rel_it] = file_durations_ms.get(rel_it, 0.0) + dt_ms
    nid = getattr(it, "nodeid", "") or ""
    if nid:
        fk = _base_fn_key(rel_it, nid)
        file_durations_ms[fk] = file_durations_ms.get(fk, 0.0) + dt_ms
        if dt_ms >= 50.0:
            nk = f"node::{nid}"
            file_durations_ms[nk] = max(file_durations_ms.get(nk, 0.0), dt_ms)
    xg = _xdist_group_name(it)
    if xg:
        xk = f"xgroup::{xg}"
        file_durations_ms[xk] = file_durations_ms.get(xk, 0.0) + dt_ms


def _clear_item_memory(it: Any) -> None:
    fa = getattr(it, "funcargs", None)
    if isinstance(fa, dict) and fa:
        fa.clear()


def _clear_module_requests(items: list[Any], stack_empty: bool) -> None:
    if not stack_empty:
        return
    for done_it in items:
        try:
            if getattr(done_it, "_request", None) is not None:
                done_it._request = None
        except Exception:
            pass


def _norm_hermetic_paths(paths: list[str] | tuple[str, ...] | None) -> frozenset[str]:
    out: set[str] = set()
    for raw in paths or ():
        if not isinstance(raw, str):
            continue
        s = raw.replace("\\", "/").strip()
        while s.startswith("./"):
            s = s[2:]
        if s:
            out.add(s)
    return frozenset(out)


def _is_env_truthy(name: str) -> bool:
    return os.environ.get(name, "").strip().lower() in ("1", "true", "yes", "on")


def _make_subproc_zygote_mgr(
    root: Path,
    disabled: bool,
    prewarm_cexts: list[str] | None = None,
) -> Any:
    if disabled or _is_env_truthy("RYJIN_NO_SUBPROC_ZYGOTE"):
        return None
    try:
        from ryjin import _subproc_zygote as _sz
    except Exception:
        return None
    if not _sz.is_supported():
        return None
    return _sz.SubprocZygoteManager(root, enabled=True, prewarm_cexts=prewarm_cexts)


def _install_subproc_zygote_hook(cfg: dict[str, Any] | None) -> Any:
    if not cfg or not cfg.get("enabled"):
        return None
    try:
        from ryjin import _subproc_zygote as _sz
    except Exception:
        return None
    _sz.install_popen_hook(cfg)
    return _sz


def _load_replay_allow_pure_binaries(root: Path) -> tuple[str, ...]:
    pp = root / "pyproject.toml"
    if not pp.is_file():
        return ()
    try:
        import tomllib

        data = tomllib.loads(pp.read_text(encoding="utf-8", errors="ignore"))
        replay_tbl = ((data.get("tool") or {}).get("ryjin") or {}).get("replay")
        if not isinstance(replay_tbl, dict):
            return ()
        bins = replay_tbl.get("allow_pure_binaries")
        if not isinstance(bins, list):
            return ()
        out: list[str] = []
        for b in bins:
            if isinstance(b, str):
                base = os.path.basename(b.strip()).lower()
                if base and base not in out:
                    out.append(base)
        return tuple(out)
    except Exception:
        return ()


def _new_replay_recorder(
    root_real: str,
    test_file: str,
    cov_ctrl: Any,
    enable_cov: bool,
    cov_branch: bool,
    parent_base: Any,
    plan: dict[str, Any],
) -> Any:
    from ryjin._replay_capsule import CapsuleReplayRecorder

    bt_real = str(parent_base) if parent_base is not None else None
    return CapsuleReplayRecorder(
        root_real=root_real,
        test_file=test_file,
        cov_ctrl=cov_ctrl,
        enable_cov=enable_cov,
        cov_branch=cov_branch,
        basetemp_real=bt_real,
        import_cov=plan.get("import_cov") or {},
        import_branches=plan.get("import_branches") or {},
        allow_pure_binaries=plan.get("replay_allow_pure_binaries") or (),
    )


def _flush_active_replay_recorder(
    active_rec_state: list[Any],
    *,
    counts: list[int],
    failures: list[dict[str, Any]],
    reruns_total: int,
    flaky_total: int,
    test_cases: list[dict[str, Any]],
    phase_durations: list[Any],
    cleared_lastfailed: set[str],
    replay_capsules: list[dict[str, Any]],
    all_items: list[Any],
    sess: Any,
    exc_info: tuple[Any, Any, Any] = (None, None, None),
) -> None:
    st = active_rec_state[0]
    if st is None:
        return
    active_rec_state[0] = None
    _g_rel, rec_cap, p0, s0, x0, f0, r0, fl0, tc0, pd0, cl0, t_cap0, g_idxs_acc = st
    try:
        rec_cap.__exit__(*exc_info)
    finally:
        if exc_info[0] is None:
            replay_capsules.append(
                rec_cap.build_record(
                    passed=counts[0] - p0,
                    failed=len(failures) - f0,
                    skipped=(counts[1] - s0) + (counts[2] - x0),
                    reruns=reruns_total - r0,
                    flaky=flaky_total - fl0,
                    duration_ms=(time.perf_counter() - t_cap0) * 1000.0,
                    test_cases=test_cases[tc0:],
                    cleared_lastfailed=sorted(cleared_lastfailed - cl0),
                    phase_durations=[[ms, w_s, nid] for ms, w_s, nid in phase_durations[pd0:]],
                )
            )
        _clear_module_requests([all_items[idx_m] for idx_m in g_idxs_acc], not sess._setupstate.stack)


def _enter_replay_group(
    active_rec_state: list[Any],
    g_rel: str,
    g_idxs: list[int],
    *,
    root_real: str,
    cov_ctrl: Any,
    enable_cov: bool,
    cov_branch: bool,
    parent_base: Any,
    plan: dict[str, Any],
    counts: list[int],
    failures: list[dict[str, Any]],
    reruns_total: int,
    flaky_total: int,
    test_cases: list[dict[str, Any]],
    phase_durations: list[Any],
    cleared_lastfailed: set[str],
    replay_capsules: list[dict[str, Any]],
    all_items: list[Any],
    sess: Any,
) -> None:
    st = active_rec_state[0]
    if st is not None and st[0] == g_rel:
        st[12].extend(g_idxs)
        return
    if st is not None:
        _flush_active_replay_recorder(
            active_rec_state,
            counts=counts,
            failures=failures,
            reruns_total=reruns_total,
            flaky_total=flaky_total,
            test_cases=test_cases,
            phase_durations=phase_durations,
            cleared_lastfailed=cleared_lastfailed,
            replay_capsules=replay_capsules,
            all_items=all_items,
            sess=sess,
        )
    rec_cap = _new_replay_recorder(
        root_real, g_rel, cov_ctrl, enable_cov, cov_branch, parent_base, plan
    )
    p0, s0, x0, f0 = counts[0], counts[1], counts[2], len(failures)
    r0, fl0, tc0, pd0 = reruns_total, flaky_total, len(test_cases), len(phase_durations)
    cl0 = set(cleared_lastfailed)
    t_cap0 = time.perf_counter()
    rec_cap.__enter__()
    active_rec_state[0] = (
        g_rel,
        rec_cap,
        p0,
        s0,
        x0,
        f0,
        r0,
        fl0,
        tc0,
        pd0,
        cl0,
        t_cap0,
        list(g_idxs),
    )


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
    emit_test_cases: bool = False,
    cov_sources: list[str] | None = None,
    cov_paths: list[list[str]] | tuple[tuple[str, ...], ...] | None = None,
    emit_progress: Any = None,
    prog_q: Any = None,
    maxfail_limit: int | None = None,
    abort_mv: Any = None,
    fail_q: Any = None,
    shared_check_abort: Any = None,
    shared_report_fail: Any = None,
    prev_lastfailed: list[str] | set[str] | None = None,
    expect_red: bool = False,
    capture_durations: bool = False,
    durations_n: int | None = None,
    durations_min: float = 0.005,
    worker_id_label: str = "master",
    testrun_uid: str = "",
    set_xdist_env: bool = False,
    requested_workers: int = 1,
    cov_branch: bool = False,
    no_fast_asgi: bool = False,
    subproc_zygote_cfg: dict[str, Any] | None = None,
    replay_record: bool = False,
    async_io_concurrency: int = 1,
    hermetic_async_files: list[str] | None = None,
    cov_context: str | None = None,
    active_status_path: str | None = None,
    tc_stream_path: str | None = None,
) -> dict[str, Any]:
    """Runs inside a `PEP 734` sub-interpreter (or `inproc-serial` / `--dap`) with isolated
    `sys.monitoring` tool slots (`DEBUGGER=0`, `PROBE=3`, `COV=1`)."""
    from _pytest.outcomes import Exit as _PytestExit, Skipped, XFailed
    from _pytest.python import Class

    snap_mod = None
    if snapshot_update:
        import ryjin.snapshot  # noqa: F401
        _rsnap = sys.modules["ryjin.snapshot"]
        _rsnap._reset_update_mode(True)
        snap_mod = _rsnap

    t0 = time.perf_counter()
    root_real = os.path.realpath(str(root))
    global _COLLECTED_TEST_RELS
    _COLLECTED_TEST_RELS = set(plan.get("collected_test_files") or ())
    cfg = plan["cfg"]
    sess = plan["sess"]
    _apply_worker_xdist_identity(
        cfg,
        sess,
        wid_label=worker_id_label,
        run_uid=testrun_uid,
        set_env=set_xdist_env,
        requested_workers=requested_workers,
    )
    sess.testsfailed = 0
    sess.shouldfail = False
    sess.shouldstop = False
    parent_base = plan["parent_base"]
    all_items = plan["all_items"]
    units = plan["units"]
    n_units = len(units)
    pinned_w0 = plan["pinned_w0"]
    direct_single = plan["direct_single"]
    direct_plans = plan.get("direct_plans") or [None] * len(all_items)
    base_direct_warn_filters = plan.get("base_direct_warn_filters")
    eff_maxfail = max(0, int(maxfail_limit if maxfail_limit is not None else plan.get("eff_maxfail", 0)))
    maxfail_reached = False
    session_exit_code: int | None = None
    session_exit_reason: str | None = None
    local_reported_failures = 0
    prev_lf_set: set[str] = set(prev_lastfailed) if prev_lastfailed else set()
    cleared_lastfailed: set[str] = set()
    last_item_box: list[Any] = [None]
    item_retry_policies = plan.get("item_retry_policies") or [(0, 0.0)] * len(all_items)
    compiled_only_rerun = plan.get("compiled_only_rerun") or []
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

    cov_hits: dict[str, set[int]] = {}
    branch_arcs: dict[str, set[tuple[int, int]]] = {}
    dyn_reach: dict[str, set[str]] = {}
    file_durations_ms: dict[str, float] = {}
    active_test_rel = [""]
    last_env_rel = [""]
    item_hit_project = [False]
    cov_ctrl = _ScopedCoverageController(
        root_real=root_real,
        cov_sources=cov_sources,
        enable_cov=enable_cov,
        track_dyn_reach=track_dyn_reach,
        active_test_rel=active_test_rel,
        cov_hits=cov_hits,
        dyn_reach=dyn_reach,
        track_project_hit=bool(llm or expect_red),
        item_hit_project=item_hit_project,
        cov_branch=cov_branch,
        branch_arcs=branch_arcs,
        cov_paths=cov_paths,
        replay_record=replay_record,
        basetemp=str(parent_base) if parent_base is not None else None,
    )
    cov_ctrl.install()
    sz_mod = _install_subproc_zygote_hook(subproc_zygote_cfg)
    replay_capsules: list[dict[str, Any]] = []
    fast_asgi_enabled = (not no_fast_asgi) and os.environ.get("RYJIN_NO_FAST_ASGI") != "1"
    if fast_asgi_enabled:
        _install_fast_asgi_hook(no_fast_asgi=False)
    _set_fast_asgi_worker_active(fast_asgi_enabled)

    if prog_q is not None:
        prog_batcher: _ProgressBatcher | None = _ProgressBatcher(
            lambda ev: prog_q.put(json.dumps(ev, ensure_ascii=False))
        )
    elif emit_progress is not None:
        prog_batcher = _ProgressBatcher(emit_progress)
    else:
        prog_batcher = None

    counts = [0, int(plan.get("collect_skipped", 0)) if wid == 0 else 0, 0]
    failures: list[dict[str, Any]] = []
    reruns_total = 0
    flaky_total = 0
    init_test_cases: list[dict[str, Any]] = (
        [dict(tc) for tc in (plan.get("collect_skipped_cases") or ())]
        if (emit_test_cases and wid == 0)
        else []
    )
    tc_stream: _FlushingTestCaseList | None = (
        _FlushingTestCaseList(init_test_cases, tc_stream_path)
        if (emit_test_cases and tc_stream_path)
        else None
    )
    test_cases: list[dict[str, Any]] = tc_stream if tc_stream is not None else init_test_cases
    tc_sink = test_cases if emit_test_cases else None
    junit_log_pass = _junit_log_pass_enabled(cfg, emit_test_cases)
    pending_fail_refs: dict[tuple[str, str], dict[str, Any]] = {}
    async_runner_box: list[Any] = [None]
    phase_durations: list[tuple[float, str, str]] = []
    hidden_durations = [0]
    eff_dur_min = max(0.0, float(durations_min))
    eff_dur_n = int(durations_n) if durations_n is not None else 0

    def _record_phase_dur(dur_s: float, when: str, node_id: str) -> None:
        if not capture_durations:
            return
        if dur_s < eff_dur_min:
            hidden_durations[0] += 1
            return
        phase_durations.append((round(dur_s * 1000.0, 3), when, node_id))

    _phase_cb = _record_phase_dur if capture_durations else None

    def _build_fail_entry(report: Any, prefix_txt: str = "", track_pending: bool = True) -> dict[str, Any]:
        raw_txt = getattr(report, "longreprtext", None) or str(report.longrepr)
        if prefix_txt:
            raw_txt = f"{prefix_txt}{raw_txt}"
        msg = _format_llm_longrepr_text(raw_txt, root_real) if (llm and not llm_full_tb) else raw_txt
        sec_txt = _format_report_sections(report, compact=(llm and not llm_full_tb))
        if sec_txt:
            msg = f"{msg.rstrip()}\n{sec_txt.rstrip()}"
        when = getattr(report, "when", "call")
        stage = when if when in ("collect", "setup", "call", "teardown") else "call"
        exc_type_name = _extract_exc_type_from_report(report, raw_txt, stage)
        entry: dict[str, Any] = {
            "node_id": report.nodeid,
            "duration_ms": round(getattr(report, "duration", 0.0) * 1000.0, 2),
            "stage": stage,
            "exc_type": exc_type_name,
            "hit_project_code": bool(item_hit_project[0]) if stage != "collect" else False,
            "longrepr": _scrub_secrets_in_text(msg),
        }
        if _is_first_party_missing_symbol(exc_type_name, None, raw_txt, root_real):
            entry["first_party_missing_symbol"] = True
        if capture_locals:
            entry["locals"] = None
        if track_pending:
            pending_fail_refs[(report.nodeid, when)] = entry
        return entry

    def _check_abort() -> bool:
        nonlocal maxfail_reached
        if session_exit_code is not None:
            return True
        if abort_mv is not None and abort_mv[1] != 0:
            return True
        if maxfail_reached:
            return True
        if eff_maxfail <= 0:
            return False
        if abort_mv is not None:
            if abort_mv[0] != 0:
                maxfail_reached = True
                return True
            return False
        if shared_check_abort is not None:
            if shared_check_abort():
                maxfail_reached = True
                return True
            return False
        if len(failures) >= eff_maxfail or local_reported_failures >= eff_maxfail:
            maxfail_reached = True
            return True
        return False

    def _record_final_failure(delta: int) -> bool:
        nonlocal maxfail_reached, local_reported_failures
        if delta <= 0 or eff_maxfail <= 0:
            return False
        if abort_mv is not None and fail_q is not None:
            cur = int(fail_q.get())
            nxt = cur
            try:
                nxt = cur + int(delta)
                if nxt >= eff_maxfail:
                    abort_mv[0] = 1
                    maxfail_reached = True
            finally:
                fail_q.put(nxt)
            return maxfail_reached
        if shared_report_fail is not None:
            if shared_report_fail(int(delta)):
                maxfail_reached = True
            return maxfail_reached
        local_reported_failures += int(delta)
        if len(failures) >= eff_maxfail or local_reported_failures >= eff_maxfail:
            maxfail_reached = True
        return maxfail_reached

    class Rec:
        def __init__(self) -> None:
            self.active: dict[str, Any] | None = None
            self.build_fail_entry = _build_fail_entry

        def begin_attempt(self) -> dict[str, Any]:
            pending_fail_refs.clear()
            self.active = _new_attempt_state()
            return self.active

        def end_attempt(self) -> None:
            self.active = None
            pending_fail_refs.clear()

        def pytest_runtest_logreport(self, report: Any) -> None:
            if self.active is not None:
                _record_attempt_report(self.active, report, _build_fail_entry, record_phase_fn=_phase_cb)
                return
            if type(report).__name__ == "SubtestReport":
                if report.failed:
                    failures.append(_build_fail_entry(report, track_pending=False))
                    if prog_batcher is not None:
                        prog_batcher.record(failed=1, file=active_test_rel[0])
                    _record_final_failure(1)
                elif report.skipped:
                    counts[1] += 1
                    if prog_batcher is not None:
                        prog_batcher.record(skipped=1, file=active_test_rel[0])
                return
            if _phase_cb is not None and getattr(report, "when", "") in ("setup", "call", "teardown"):
                _phase_cb(float(getattr(report, "duration", 0.0) or 0.0), report.when, report.nodeid)
            if report.when == "call":
                if report.outcome == "passed":
                    counts[0] += 1
                    if prog_batcher is not None:
                        prog_batcher.record(passed=1, file=active_test_rel[0])
                elif report.outcome == "skipped":
                    counts[1] += 1
                    if prog_batcher is not None:
                        prog_batcher.record(skipped=1, file=active_test_rel[0])
                elif report.outcome == "xfailed":
                    counts[2] += 1
                    if prog_batcher is not None:
                        prog_batcher.record(skipped=1, file=active_test_rel[0])
                else:
                    failures.append(_build_fail_entry(report))
                    if prog_batcher is not None:
                        prog_batcher.record(failed=1, file=active_test_rel[0])
                    _record_final_failure(1)
            elif report.when in ("setup", "teardown") and report.skipped:
                if hasattr(report, "wasxfail"):
                    counts[2] += 1
                else:
                    counts[1] += 1
                if prog_batcher is not None:
                    prog_batcher.record(skipped=1, file=active_test_rel[0])
            elif report.failed:
                failures.append(_build_fail_entry(report, prefix_txt=f"error_{report.when}: "))
                if prog_batcher is not None:
                    prog_batcher.record(failed=1, file=active_test_rel[0])
                _record_final_failure(1)

        def pytest_exception_interact(self, node: Any, call: Any, report: Any) -> None:
            if on_exception is not None and report.failed:
                try:
                    on_exception(node, call, report)
                except Exception:
                    pass
            if not report.failed or getattr(call, "excinfo", None) is None:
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
            if entry is not None:
                entry["exc_type"] = getattr(exc_type, "__name__", str(exc_type))
                extra_secrets = _collect_tb_secret_values(tb, root_real) if tb is not None else set()
                if _is_first_party_missing_symbol(exc_type, exc_val, str(entry.get("longrepr") or ""), root_real):
                    entry["first_party_missing_symbol"] = True
                if tb is not None:
                    if _tb_hits_project_code(tb, root_real):
                        entry["hit_project_code"] = True
                    if llm and not llm_full_tb:
                        sec_txt = _format_report_sections(report, compact=True)
                        entry["longrepr"] = _format_llm_traceback(exc_type, exc_val, tb, root_real)
                        if sec_txt:
                            entry["longrepr"] = f"{entry['longrepr'].rstrip()}\n{sec_txt.rstrip()}"
                    if capture_locals:
                        entry["locals"] = _extract_tb_locals(tb, root_real, secret_sink=extra_secrets)
                _scrub_failure_entry(entry, extra_secrets)
            if self.active is not None:
                _record_attempt_exception(self.active, entry, exc_type, exc_val)
            tb = None
            exc_val = None

    rec = Rec()
    rec._ryjin_internal_token = _INTERNAL_PLUGIN_TOKEN
    timeout_plug = _make_native_timeout_plugin(cfg)
    cfg.pluginmanager.register(rec, f"ryjin_sub_rec_{wid}")
    cfg.pluginmanager.register(timeout_plug, f"ryjin_sub_timeout_{wid}")
    active_tracker = _WorkerActiveTracker(active_status_path)
    devnull_out = io.StringIO()
    devnull_err = io.StringIO()
    fd_cap = _make_direct_fd_capture(cfg, in_subinterpreter=bool(plan.get("in_subinterpreter", False)))
    orig_out, orig_err = sys.stdout, sys.stderr
    sys.stdout, sys.stderr = devnull_out, devnull_err
    update_env_test = enable_cov or track_dyn_reach
    hyp_plugin_loaded = bool(plan.get("hyp_plugin_loaded", False))
    eff_async_io_conc = max(1, int(async_io_concurrency or 1))
    hermetic_async_set = _norm_hermetic_paths(
        hermetic_async_files if hermetic_async_files is not None else plan.get("hermetic_async_files")
    )
    extra_cli_args_plan = plan.get("extra_cli_args") or ()
    has_cov_context_flag = (
        bool(cov_context)
        or bool(plan.get("cov_context"))
        or bool(getattr(getattr(cfg, "option", None), "cov_context", None))
        or bool(getattr(getattr(cfg, "option", None), "ryjin_cov_context", None))
        or any(a == "--cov-context" or a.startswith("--cov-context=") for a in extra_cli_args_plan)
    )
    lane1_batch_allowed = (
        eff_async_io_conc > 1
        and bool(hermetic_async_set)
        and not replay_record
        and not has_cov_context_flag
        and not emit_test_cases
        and eff_maxfail <= 0
        and not probes
        and not expect_red
        and plan.get("randomly_seed") is None
        and not s_direct
        and not t_direct
        and not snapshot_update
    )

    def _can_direct(idx: int) -> bool:
        dp = direct_plans[idx]
        if not (
            direct_single[idx]
            and dp is not None
            and not (hyp_plugin_loaded and "hypothesis" in sys.modules)
        ):
            return False
        if dp[0] and any(st[1] in ("async_val", "async_gen") for st in dp[5]):
            t_sec, t_method, t_fo = _resolve_item_timeout(all_items[idx], cfg)
            if t_sec is not None and t_sec > 0.0 and t_fo and not _can_use_signal_timeout(t_method):
                return False
        return True

    def _can_batch_item(idx: int, rel_path: str) -> bool:
        if not lane1_batch_allowed or rel_path not in hermetic_async_set:
            return False
        if not _can_direct(idx):
            return False
        dp = direct_plans[idx]
        if dp is None or len(dp) < 11 or not bool(dp[10]):
            return False
        if item_retry_policies[idx][0] != 0:
            return False
        if _resolve_item_timeout(all_items[idx], cfg)[0] is not None:
            return False
        return True

    def run_std_indices(indices: list[int], next_after_unit: Any = None) -> None:
        nonlocal reruns_total, flaky_total
        pos_i = 0
        n_indices = len(indices)
        while pos_i < n_indices:
            if _check_abort():
                break
            k = indices[pos_i]
            it = all_items[k]
            last_item_box[0] = it
            rel_it = _normalize_rel_posix(str(it.path), root_real)
            active_test_rel[0] = rel_it
            if update_env_test and rel_it != last_env_rel[0]:
                os.environ["RYJIN_ACTIVE_TEST_FILE"] = rel_it
                last_env_rel[0] = rel_it
            if lane1_batch_allowed and _can_batch_item(k, rel_it):
                end_i = pos_i + 1
                while end_i < n_indices:
                    k2 = indices[end_i]
                    rel2 = _normalize_rel_posix(str(all_items[k2].path), root_real)
                    if rel2 != rel_it or not _can_batch_item(k2, rel2):
                        break
                    end_i += 1
                if end_i - pos_i >= 2:
                    batch_slice = indices[pos_i:end_i]
                    last_item_box[0] = all_items[batch_slice[-1]]
                    cov_ctrl.reset_item_project_hit()
                    active_tracker.set_active(all_items[batch_slice[0]].nodeid)
                    prev_b_out, prev_b_err = sys.stdout, sys.stderr
                    sys.stdout, sys.stderr = devnull_out, devnull_err
                    try:
                        _run_direct_async_batch(
                            batch_indices=batch_slice,
                            rel_it=rel_it,
                            all_items=all_items,
                            direct_plans=direct_plans,
                            cfg=cfg,
                            sess=sess,
                            root_real=root_real,
                            llm=llm,
                            llm_full_tb=llm_full_tb,
                            capture_locals=capture_locals,
                            Skipped=Skipped,
                            XFailed=XFailed,
                            async_io_concurrency=eff_async_io_conc,
                            async_runner_box=async_runner_box,
                            counts=counts,
                            failures=failures,
                            cleared_lastfailed=cleared_lastfailed,
                            prev_lf_set=prev_lf_set,
                            file_durations_ms=file_durations_ms,
                            prog_batcher=prog_batcher,
                            record_phase_fn=_phase_cb,
                            base_warn_filters=base_direct_warn_filters,
                            item_hit_project=item_hit_project,
                            record_final_failure_fn=_record_final_failure,
                        )
                    finally:
                        active_tracker.clear()
                        sys.stdout, sys.stderr = prev_b_out, prev_b_err
                        _reset_capture_bufs(devnull_out, devnull_err)
                    pos_i = end_i
                    continue
            t_it0 = time.perf_counter()
            prev_fail_len = len(failures)
            prev_ok_total = counts[0] + counts[1] + counts[2]
            cov_ctrl.reset_item_project_hit()
            active_tracker.set_active(it.nodeid)
            try:
                if _can_direct(k):
                    cls_p = it.getparent(Class)
                    nxt = all_items[indices[pos_i + 1]] if pos_i + 1 < n_indices else next_after_unit
                    # Rebind around each direct item because capturemanager may swap stdio during prior protocol items.
                    prev_d_out, prev_d_err = sys.stdout, sys.stderr
                    sys.stdout, sys.stderr = devnull_out, devnull_err
                    if fd_cap is not None:
                        fd_cap.enter()
                    td_skips: list[str] = []
                    try:
                        call_outcome, fail_entries = _run_direct_item(
                            it=it,
                            direct_plan=direct_plans[k],
                            cfg=cfg,
                            sess=sess,
                            cls_p=cls_p,
                            nxt=nxt,
                            s_direct=s_direct,
                            t_direct=t_direct,
                            root_real=root_real,
                            llm=llm,
                            llm_full_tb=llm_full_tb,
                            capture_locals=capture_locals,
                            t_it0=t_it0,
                            Skipped=Skipped,
                            XFailed=XFailed,
                            item_hit_project=item_hit_project,
                            async_runner_box=async_runner_box,
                            record_phase_fn=_phase_cb,
                            base_warn_filters=base_direct_warn_filters,
                            test_cases_out=tc_sink,
                            devnull_out=devnull_out,
                            devnull_err=devnull_err,
                            junit_log_pass=junit_log_pass,
                            td_skip_sink=td_skips,
                            fd_cap=fd_cap,
                        )
                    finally:
                        sys.stdout, sys.stderr = prev_d_out, prev_d_err
                    if call_outcome == "passed":
                        counts[0] += 1
                        if prog_batcher is not None:
                            prog_batcher.record(passed=1, file=rel_it)
                    elif call_outcome == "skipped":
                        counts[1] += 1
                        if prog_batcher is not None:
                            prog_batcher.record(skipped=1, file=rel_it)
                    elif call_outcome == "xfailed":
                        counts[2] += 1
                        if prog_batcher is not None:
                            prog_batcher.record(skipped=1, file=rel_it)
                    for td_sk_kind in td_skips:
                        counts[2 if td_sk_kind == "xfailed" else 1] += 1
                        if prog_batcher is not None:
                            prog_batcher.record(skipped=1, file=rel_it)
                    for fe in fail_entries:
                        failures.append(fe)
                        if prog_batcher is not None:
                            prog_batcher.record(failed=1, file=rel_it)
                        _record_final_failure(1)
                else:
                    if fd_cap is not None:
                        fd_cap.exit()
                    fnames_s = getattr(it, "fixturenames", ())
                    uses_pytester_s = "pytester" in fnames_s or "testdir" in fnames_s
                    restore_xdist_s = False
                    if set_xdist_env and uses_pytester_s:
                        os.environ.pop("PYTEST_XDIST_WORKER", None)
                        os.environ.pop("PYTEST_XDIST_TESTRUNUID", None)
                        restore_xdist_s = requested_workers > 1
                    try:
                        nxt_idx = indices[pos_i + 1] if pos_i + 1 < n_indices else None
                        if nxt_idx is not None:
                            nxt = sess if _can_direct(nxt_idx) else all_items[nxt_idx]
                        else:
                            nxt = next_after_unit
                        item_reruns, item_delay = item_retry_policies[k]
                        if item_reruns > 0 or emit_test_cases:
                            r_inc, f_inc = _run_item_with_retry(
                                cfg=cfg,
                                sess=sess,
                                it=it,
                                nxt=nxt,
                                rec=rec,
                                item_reruns=item_reruns,
                                item_delay=item_delay,
                                compiled_only_rerun=compiled_only_rerun,
                                emit_test_cases=emit_test_cases,
                                root_real=root_real,
                                counts=counts,
                                failures=failures,
                                test_cases=test_cases,
                                prog_batcher=prog_batcher,
                                item_rel=rel_it,
                                item_hit_project=item_hit_project,
                            )
                            reruns_total += r_inc
                            flaky_total += f_inc
                            n_new_fails = len(failures) - prev_fail_len
                            if n_new_fails > 0:
                                _record_final_failure(n_new_fails)
                        else:
                            try:
                                cfg.hook.pytest_runtest_protocol(item=it, nextitem=nxt)
                            except _PytestExit:
                                raise
                            except BaseException as _proto_exc:
                                if type(_proto_exc) is KeyboardInterrupt:
                                    raise
                                if len(failures) == prev_fail_len:
                                    tb_p = _proto_exc.__traceback__
                                    msg_p = (
                                        _format_llm_traceback(type(_proto_exc), _proto_exc, tb_p, root_real)
                                        if (llm and not llm_full_tb)
                                        else "".join(traceback.format_exception(type(_proto_exc), _proto_exc, tb_p))
                                    )
                                    fe_p = {
                                        "node_id": it.nodeid,
                                        "duration_ms": round((time.perf_counter() - t_it0) * 1000.0, 2),
                                        "stage": "call",
                                        "exc_type": type(_proto_exc).__name__,
                                        "hit_project_code": bool(
                                            (item_hit_project and item_hit_project[0])
                                            or _tb_hits_project_code(tb_p, root_real)
                                        ),
                                        "longrepr": msg_p,
                                    }
                                    _scrub_failure_entry(fe_p, _collect_tb_secret_values(tb_p, root_real))
                                    failures.append(fe_p)
                                    if prog_batcher is not None:
                                        prog_batcher.record(failed=1, file=rel_it)
                                    _record_final_failure(1)
                                try:
                                    sess._setupstate.teardown_exact(nxt)
                                except BaseException:
                                    pass
                    finally:
                        if restore_xdist_s:
                            os.environ["PYTEST_XDIST_WORKER"] = worker_id_label
                            if testrun_uid:
                                os.environ["PYTEST_XDIST_TESTRUNUID"] = str(testrun_uid)
            finally:
                active_tracker.clear()
                dt_ms = (time.perf_counter() - t_it0) * 1000.0
                _record_item_duration(file_durations_ms, rel_it, it, dt_ms)
                _clear_item_memory(it)
                if prev_lf_set:
                    if rel_it in prev_lf_set:
                        cleared_lastfailed.add(rel_it)
                    if len(failures) == prev_fail_len and (counts[0] + counts[1] + counts[2]) > prev_ok_total:
                        if it.nodeid in prev_lf_set:
                            cleared_lastfailed.add(it.nodeid)
            pos_i += 1

    active_rec_state: list[Any] = [None]

    def _flush_active_replay(exc_info: tuple[Any, Any, Any] = (None, None, None)) -> None:
        _flush_active_replay_recorder(
            active_rec_state,
            counts=counts,
            failures=failures,
            reruns_total=reruns_total,
            flaky_total=flaky_total,
            test_cases=test_cases,
            phase_durations=phase_durations,
            cleared_lastfailed=cleared_lastfailed,
            replay_capsules=replay_capsules,
            all_items=all_items,
            sess=sess,
            exc_info=exc_info,
        )

    def _run_file_unit(indices: list[int], next_after_unit: Any = None) -> None:
        if not indices:
            return
        if not replay_record:
            run_std_indices(indices, next_after_unit)
            _clear_module_requests([all_items[idx_m] for idx_m in indices], not sess._setupstate.stack)
            return
        groups_by_rel: list[tuple[str, list[int]]] = []
        for idx_r in indices:
            r_rel = _normalize_rel_posix(str(all_items[idx_r].path), root_real)
            if groups_by_rel and groups_by_rel[-1][0] == r_rel:
                groups_by_rel[-1][1].append(idx_r)
            else:
                groups_by_rel.append((r_rel, [idx_r]))
        for g_pos, (g_rel, g_idxs) in enumerate(groups_by_rel):
            nxt_after = all_items[groups_by_rel[g_pos + 1][1][0]] if g_pos + 1 < len(groups_by_rel) else next_after_unit
            _enter_replay_group(
                active_rec_state,
                g_rel,
                g_idxs,
                root_real=root_real,
                cov_ctrl=cov_ctrl,
                enable_cov=enable_cov,
                cov_branch=cov_branch,
                parent_base=parent_base,
                plan=plan,
                counts=counts,
                failures=failures,
                reruns_total=reruns_total,
                flaky_total=flaky_total,
                test_cases=test_cases,
                phase_durations=phase_durations,
                cleared_lastfailed=cleared_lastfailed,
                replay_capsules=replay_capsules,
                all_items=all_items,
                sess=sess,
            )
            run_std_indices(g_idxs, nxt_after)

    def _next_after_unit(next_u_idx: int) -> Any:
        if next_u_idx < 0 or next_u_idx >= n_units:
            return None
        nkind, npayload = units[next_u_idx]
        if nkind == "sym" or not npayload:
            return sess
        first_idx = npayload[0]
        return sess if _can_direct(first_idx) else all_items[first_idx]

    _next_u_file = f"{active_status_path}.next_u" if active_status_path else None

    def _set_sub_prefetched_u(val: int | None) -> None:
        if not _next_u_file:
            return
        try:
            if val is None or val < 0 or val >= n_units:
                if os.path.exists(_next_u_file):
                    os.unlink(_next_u_file)
            else:
                with open(_next_u_file, "w", encoding="ascii") as _nuf:
                    _nuf.write(str(val))
        except OSError:
            pass

    try:
        try:
            pending_u_idx: int | None = None
            if wid == 0 and pinned_w0 and not _check_abort():
                pending_u_idx = work_q.get()
                _set_sub_prefetched_u(pending_u_idx)
                _run_file_unit(pinned_w0, _next_after_unit(pending_u_idx))
                if prog_batcher is not None:
                    prog_batcher.flush(force=True)

            if _check_abort():
                curr_u_idx = -1
            elif pending_u_idx is None:
                curr_u_idx = work_q.get()
            else:
                curr_u_idx = pending_u_idx
            _set_sub_prefetched_u(None)

            while curr_u_idx >= 0 and not _check_abort():
                next_u_idx = work_q.get()
                _set_sub_prefetched_u(next_u_idx)
                if curr_u_idx < n_units:
                    ukind, upayload = units[curr_u_idx]
                    if ukind == "sym":
                        _flush_active_replay()
                        if sess._setupstate.stack:
                            sess._setupstate.teardown_exact(sess)
                        vc = all_items[upayload]
                        last_item_box[0] = vc
                        rel_vc = _normalize_rel_posix(str(vc.path), root_real)
                        active_test_rel[0] = rel_vc
                        if update_env_test and rel_vc != last_env_rel[0]:
                            os.environ["RYJIN_ACTIVE_TEST_FILE"] = rel_vc
                            last_env_rel[0] = rel_vc
                        t_sym0 = time.perf_counter()
                        active_tracker.set_active(vc.nodeid)
                        prev_s_out, prev_s_err = sys.stdout, sys.stderr
                        sys.stdout, sys.stderr = devnull_out, devnull_err
                        try:
                            p_a, s_a, x_a, f_a = _run_symbolic_group(
                                vc,
                                s_call,
                                t_call,
                                root_real=root_real,
                                llm=llm,
                                llm_full_tb=llm_full_tb,
                                capture_locals=capture_locals,
                                should_abort_fn=_check_abort if eff_maxfail > 0 else None,
                                on_fail_fn=_record_final_failure if eff_maxfail > 0 else None,
                                prev_lastfailed_set=prev_lf_set if prev_lf_set else None,
                                cleared_out=cleared_lastfailed if prev_lf_set else None,
                                rel_vc=rel_vc,
                                item_hit_project=item_hit_project,
                                test_cases_out=tc_sink,
                                devnull_out=devnull_out,
                                devnull_err=devnull_err,
                                junit_log_pass=junit_log_pass,
                            )
                        finally:
                            active_tracker.clear()
                            sys.stdout, sys.stderr = prev_s_out, prev_s_err
                        file_durations_ms[rel_vc] = file_durations_ms.get(rel_vc, 0.0) + (
                            (time.perf_counter() - t_sym0) * 1000.0
                        )
                        counts[0] += p_a
                        counts[1] += s_a
                        counts[2] += x_a
                        if f_a:
                            failures.extend(f_a)
                        if prog_batcher is not None:
                            prog_batcher.record(
                                passed=p_a,
                                failed=len(f_a),
                                skipped=s_a + x_a,
                                file=rel_vc,
                            )
                    else:
                        _run_file_unit(upayload, _next_after_unit(next_u_idx))
                    if prog_batcher is not None:
                        prog_batcher.flush(force=True)
                    if devnull_out.tell():
                        devnull_out.seek(0)
                        devnull_out.truncate(0)
                    if devnull_err.tell():
                        devnull_err.seek(0)
                        devnull_err.truncate(0)
                if _check_abort():
                    break
                curr_u_idx = next_u_idx
                _set_sub_prefetched_u(None)
        finally:
            _flush_active_replay(sys.exc_info())

        _teardown_session_safely(cfg, sess, last_item_box[0], _build_fail_entry, failures)
    except _PytestExit as _exit_exc:
        session_exit_code = _pytest_exit_code(_exit_exc)
        session_exit_reason = _scrub_secrets_in_text(
            str(getattr(_exit_exc, "msg", None) or _exit_exc or ""),
            _collect_exc_secret_values(_exit_exc, root_real),
        )
        if abort_mv is not None:
            abort_mv[1] = 1
        _teardown_session_safely(cfg, sess, last_item_box[0], _build_fail_entry, failures)
    finally:
        _flush_active_replay(sys.exc_info())
        _set_sub_prefetched_u(None)
        active_tracker.clear()
        active_tracker.close()
        if tc_stream is not None:
            tc_stream.close()
        _set_fast_asgi_worker_active(False)
        _cleanup_fast_asgi_tls()
        if async_runner_box[0] is not None:
            try:
                async_runner_box[0].close()
            except Exception:
                pass
            async_runner_box[0] = None
        if prog_batcher is not None:
            prog_batcher.flush(force=True)
        active_test_rel[0] = ""
        if fd_cap is not None:
            fd_cap.close()
        sys.stdout, sys.stderr = orig_out, orig_err
        cfg.pluginmanager.unregister(timeout_plug)
        cfg.pluginmanager.unregister(rec)
        cov_ctrl.uninstall()
        if sz_mod is not None:
            sz_mod.install_popen_hook(None)
        if probe_mgr is not None:
            collected_probes = probe_mgr.results()
            probe_mgr.uninstall()
        else:
            collected_probes = []
        terminal_summary_lines: list[str] = []
        if finalize_session:
            try:
                _eff_exit = session_exit_code if session_exit_code is not None else (1 if failures else 0)
                cfg.hook.pytest_sessionfinish(session=sess, exitstatus=_eff_exit)
            except (KeyboardInterrupt, SystemExit):
                raise
            except _PytestExit as _sf_exit:
                session_exit_code = _pytest_exit_code(_sf_exit)
                session_exit_reason = _scrub_secrets_in_text(
                    str(getattr(_sf_exit, "msg", None) or _sf_exit or ""),
                    _collect_exc_secret_values(_sf_exit, root_real),
                )
            except BaseException as _sf_exc:
                failures.append(_make_sessionfinish_failure(_sf_exc))
            finally:
                try:
                    terminal_summary_lines = _collect_terminal_summary_lines(
                        cfg,
                        root_real,
                        passed=counts[0],
                        failed=len(failures),
                        skipped=counts[1] + counts[2],
                        failures=failures,
                    )
                except Exception:
                    terminal_summary_lines = []
                _safe_unconfigure(cfg)

    snapshot_updates = snap_mod._drain_records() if snap_mod is not None else []
    if snap_mod is not None:
        snap_mod._set_update_mode(False)

    if capture_durations and eff_dur_n > 0 and len(phase_durations) > eff_dur_n:
        phase_durations = heapq.nlargest(eff_dur_n, phase_durations)

    return {
        "wid": int(wid),
        "abandoned_timeout_thread": bool(_THREAD_TIMEOUT_ABANDONED),
        "ms": round((time.perf_counter() - t0) * 1000.0, 2),
        "passed": counts[0],
        "skipped": counts[1] + counts[2],
        "failures": failures,
        "terminal_summary_lines": terminal_summary_lines,
        "cov": cov_hits if enable_cov else {},
        "branch_arcs": branch_arcs if (enable_cov and cov_branch) else {},
        "dyn_reach": dyn_reach if track_dyn_reach else {},
        "file_durations_ms": file_durations_ms,
        "probes": collected_probes,
        "snapshot_updates": snapshot_updates,
        "reruns": reruns_total,
        "flaky": flaky_total,
        "test_cases": list(test_cases),
        "maxfail_reached": bool(maxfail_reached),
        "session_exit_code": session_exit_code,
        "session_exit_reason": session_exit_reason,
        "cleared_lastfailed": sorted(cleared_lastfailed),
        "phase_durations": [[ms, w_s, nid] for ms, w_s, nid in phase_durations],
        "hidden_durations": hidden_durations[0],
        "replay_capsules": replay_capsules,
    }


_SUBINTERP_BOOT_SNIPPET = """
import gc, json, os, pathlib, sys, traceback
gc.freeze = lambda: None
sys.path[:] = list(_ryjin_sys_path)
import zygote_host as _zh

_RYJIN_ROOT = pathlib.Path(_ryjin_root_str).resolve()
_cext_err = None
if int(_ryjin_wid) == 0:
    for _m in _ryjin_preloaded_cexts:
        try:
            __import__(_m)
        except ImportError as _ce:
            if _zh._is_pep734_cext_error(str(_ce)):
                _cext_err = str(_ce)
                break
        except Exception:
            pass
if _cext_err is not None:
    _ryjin_boot_q.put(json.dumps({
        "wid": 0,
        "ok": False,
        "exc_type": "ImportError",
        "error": _cext_err,
    }))
else:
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
            emit_test_cases=bool(_ryjin_emit_test_cases),
            reruns=int(_ryjin_reruns),
            reruns_delay=float(_ryjin_reruns_delay),
            only_rerun=list(_ryjin_only_rerun),
            snapshot_warn_unused=bool(_ryjin_snapshot_warn_unused),
            snapshot_details=bool(_ryjin_snapshot_details),
            maxfail=_ryjin_maxfail,
            lf_active=bool(_ryjin_lf_active),
            ff_active=bool(_ryjin_ff_active),
            lf_nodeids=list(_ryjin_lf_nodeids),
            has_async_tests=bool(_ryjin_has_async_tests),
            capture_durations=bool(_ryjin_capture_durations),
            ignore_globs=list(_ryjin_ignore_globs),
            deselect=list(_ryjin_deselect),
            basetemp=_ryjin_basetemp,
            config_file=_ryjin_config_file,
            rootdir=_ryjin_rootdir,
            disable_warnings=bool(_ryjin_disable_warnings),
            import_mode=_ryjin_import_mode,
            dist=_ryjin_dist,
            plugins=list(_ryjin_plugins),
            disable_plugin_autoload=bool(_ryjin_disable_plugin_autoload),
            subinterp_wid=int(_ryjin_wid),
            uses_hypothesis=_ryjin_uses_hypothesis,
            enable_cov=bool(_ryjin_enable_cov) and int(_ryjin_wid) == 0,
            cov_branch=bool(_ryjin_cov_branch) and int(_ryjin_wid) == 0,
            cov_sources=list(_ryjin_cov_sources),
            cov_paths=[list(g) for g in _ryjin_cov_paths],
            no_fast_asgi=bool(_ryjin_no_fast_asgi),
            extra_cli_args=list(_ryjin_extra_cli_args),
            replay_record=bool(_ryjin_replay_record),
            async_io_concurrency=int(_ryjin_async_io_concurrency),
            hermetic_async_files=list(_ryjin_hermetic_async_files),
            cov_context=_ryjin_cov_context,
            no_src_path=bool(globals().get("_ryjin_no_src_path", False)),
        )
        _has_tm = ("time_machine" in sys.modules or "_time_machine" in sys.modules)
        _has_django = ("pytest_django" in sys.modules)
        _has_capfd = False
        _has_custom_runtestloop = bool(_RYJIN_PLAN.get("has_custom_runtestloop", False))
        if not _RYJIN_PLAN["collection_failed"] and not _has_custom_runtestloop:
            for _it in (_RYJIN_PLAN.get("all_items") or ()):
                _fnames = getattr(_it, "fixturenames", ())
                if "capfd" in _fnames or "capfdbinary" in _fnames:
                    _has_capfd = True
                    break
        if _has_tm or _has_django or _has_capfd or _has_custom_runtestloop:
            _tr = _RYJIN_PLAN["cfg"].pluginmanager.get_plugin("terminalreporter")
            if _tr is not None:
                _RYJIN_PLAN["cfg"].pluginmanager.unregister(_tr)
            if _has_tm:
                _reason = "time_machine requires OS process isolation"
            elif _has_django:
                _reason = "pytest_django requires OS process isolation"
            elif _has_capfd:
                _reason = "capfd requires OS process fd isolation"
            else:
                _reason = "custom pytest_runtestloop hook"
            _ryjin_boot_q.put(json.dumps({
                "wid": int(_ryjin_wid),
                "ok": False,
                "retain_unclosed": bool(_has_tm),
                "exc_type": "ProcessIsolationRequired",
                "error": _reason,
            }))
        elif _RYJIN_PLAN["collection_failed"]:
            _cfg = _RYJIN_PLAN["cfg"]
            _sess = _RYJIN_PLAN["sess"]
            _tr = _cfg.pluginmanager.get_plugin("terminalreporter")
            if _tr is not None:
                _cfg.pluginmanager.unregister(_tr)
            _ryjin_boot_q.put(json.dumps({
                "wid": int(_ryjin_wid),
                "ok": True,
                "retain_unclosed": bool(_has_tm),
                "collection_failed": True,
                "collect_failures": list(_RYJIN_PLAN.get("collect_failures") or ()),
                "collect_ms": _RYJIN_PLAN["collect_ms"],
                "eff_maxfail": int(_RYJIN_PLAN.get("eff_maxfail", 0)),
            }))
        else:
            _tr = _RYJIN_PLAN["cfg"].pluginmanager.get_plugin("terminalreporter")
            if _tr is not None:
                _RYJIN_PLAN["cfg"].pluginmanager.unregister(_tr)
            _imp_cov = {
                k: sorted(v) for k, v in (_RYJIN_PLAN.get("import_cov") or {}).items()
            }
            _imp_br = {
                k: [[a, b] for (a, b) in sorted(v)]
                for k, v in (_RYJIN_PLAN.get("import_branches") or {}).items()
            }
            _col_data = {
                k: [int(st[0]), int(st[1])]
                for k, st in (_RYJIN_PLAN.get("collection_data_files") or {}).items()
            }
            _ryjin_boot_q.put(json.dumps({
                "wid": int(_ryjin_wid),
                "ok": True,
                "collection_failed": False,
                "collect_ms": _RYJIN_PLAN["collect_ms"],
                "eff_maxfail": int(_RYJIN_PLAN.get("eff_maxfail", 0)),
                "n_units": len(_RYJIN_PLAN["units"]),
                "has_pinned_w0": bool(_RYJIN_PLAN["pinned_w0"]),
                "has_custom_sessionfinish": bool(_RYJIN_PLAN["has_custom_sessionfinish"]),
                "has_conftest_report_header": bool(_RYJIN_PLAN.get("has_conftest_report_header", False)),
                "has_conftest_terminal_summary": bool(_RYJIN_PLAN.get("has_conftest_terminal_summary", False)),
                "report_header_lines": list(_RYJIN_PLAN.get("report_header_lines") or ()),
                "cap_workers_one": bool(_RYJIN_PLAN.get("cap_workers_one", False)),
                "can_reuse": bool(_RYJIN_PLAN["can_reuse_subinterp_plan"]),
                "sym_cases": _RYJIN_PLAN["sym_cases"],
                "direct_cases": _RYJIN_PLAN["direct_cases"],
                "total_cases": _RYJIN_PLAN["total_cases"],
                "collected_test_files": list(_RYJIN_PLAN.get("collected_test_files") or ()),
                "collect_skipped_cases": list(_RYJIN_PLAN.get("collect_skipped_cases") or ()),
                "import_cov": _imp_cov,
                "import_branches": _imp_br,
                "collection_symbols": list(_RYJIN_PLAN.get("collection_symbols") or ()),
                "collection_data_files": _col_data,
            }))
    except BaseException as _exc:
        _retain_unclosed = bool("time_machine" in sys.modules or "_time_machine" in sys.modules)
        if _zh._is_pytest_usage_error(_exc):
            _ryjin_boot_q.put(json.dumps({
                "wid": int(_ryjin_wid),
                "ok": False,
                "retain_unclosed": _retain_unclosed,
                "usage_error": str(_exc),
            }))
        else:
            _ryjin_boot_q.put(json.dumps({
                "wid": int(_ryjin_wid),
                "ok": False,
                "retain_unclosed": _retain_unclosed,
                "exc_type": type(_exc).__name__,
                "error": f"{_exc}\\n{traceback.format_exc()}",
            }))
"""

_SUBINTERP_RUN_SNIPPET = """
import pickle as _pkl
import zygote_host as _zh
# Never run `_ensure_unconfigure()` concurrently across 3.14t sub-interpreter threads.
try:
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
        emit_test_cases=bool(_ryjin_emit_test_cases),
        cov_sources=list(_ryjin_cov_sources),
        cov_paths=[list(g) for g in _ryjin_cov_paths],
        prog_q=_ryjin_prog_q,
        maxfail_limit=int(_ryjin_maxfail),
        abort_mv=_ryjin_abort_mv,
        fail_q=_ryjin_fail_q,
        prev_lastfailed=list(_ryjin_prev_lastfailed),
        expect_red=bool(_ryjin_expect_red),
        capture_durations=bool(_ryjin_capture_durations),
        durations_n=_ryjin_durations_n,
        durations_min=float(_ryjin_durations_min),
        worker_id_label=("master" if int(_ryjin_req_workers) <= 1 else f"gw{int(_ryjin_wid)}"),
        testrun_uid=str(_ryjin_run_uid),
        set_xdist_env=False,
        requested_workers=int(_ryjin_req_workers),
        cov_branch=bool(_ryjin_cov_branch),
        no_fast_asgi=bool(_ryjin_no_fast_asgi),
        subproc_zygote_cfg=(json.loads(_ryjin_subproc_zygote_cfg_json) if _ryjin_subproc_zygote_cfg_json else None),
        replay_record=bool(_ryjin_replay_record),
        async_io_concurrency=int(_ryjin_async_io_concurrency),
        hermetic_async_files=list(_ryjin_hermetic_async_files),
        cov_context=_ryjin_cov_context,
        active_status_path=_ryjin_active_status_path,
        tc_stream_path=_ryjin_tc_stream_path,
    )
    _ryjin_last_failed = len(_res["failures"])
    _ryjin_last_exitstatus = (
        _res["session_exit_code"]
        if _res.get("session_exit_code") is not None
        else (1 if _ryjin_last_failed else 0)
    )
    _ryjin_res_q.put(_pkl.dumps(_res, protocol=5))
finally:
    _ryjin_abort_mv = None
    _ryjin_fail_q = None
"""

_SUBINTERP_FINALIZE_SNIPPET = """
import json
try:
    _cfg = _RYJIN_PLAN["cfg"]
    _sess = _RYJIN_PLAN["sess"]
    _cfg.hook.pytest_sessionfinish(session=_sess, exitstatus=_ryjin_last_exitstatus)
    if bool(_ryjin_unconfigure):
        _zh._safe_unconfigure(_cfg)
    _ryjin_fin_q.put(json.dumps({"ok": True}))
except BaseException as _exc:
    _ryjin_fin_q.put(json.dumps({"ok": False, "error": str(_exc)}))
"""

_SUBINTERP_SUMMARY_SNIPPET = """
import json
import os
import zygote_host as _zh
try:
    _cfg = _RYJIN_PLAN["cfg"]
    _args = json.loads(_ryjin_summary_args)
    _rr = os.path.realpath(str(_RYJIN_ROOT))
    _hdr = (
        _zh._collect_report_header_lines(_cfg, _rr)
        if bool(_args.get("refresh_header", False))
        else []
    )
    _sum = (
        _zh._collect_terminal_summary_lines(
            _cfg,
            _rr,
            passed=int(_args.get("passed", 0)),
            failed=int(_args.get("failed", 0)),
            skipped=int(_args.get("skipped", 0)),
            failures=list(_args.get("failures") or ()),
        )
        if bool(_args.get("run_summary", False))
        else []
    )
    if bool(_args.get("unconfigure", False)):
        _zh._safe_unconfigure(_cfg)
    _ryjin_sum_q.put(json.dumps({"ok": True, "header": _hdr, "summary": _sum}))
except BaseException as _exc:
    _ryjin_sum_q.put(json.dumps({"ok": False, "header": [], "summary": [], "error": str(_exc)}))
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
        total_cases: int = 0,
        eff_maxfail: int = 0,
        requested_workers: int = 1,
        collected_test_files: list[str] | None = None,
        import_cov: dict[str, set[int]] | None = None,
        import_branches: dict[str, set[tuple[int, int]]] | None = None,
        collection_symbols: list[list[str]] | None = None,
        collection_data_files: dict[str, tuple[int, int]] | None = None,
        collect_skipped_cases: list[dict[str, Any]] | None = None,
        has_conftest_report_header: bool = False,
        has_conftest_terminal_summary: bool = False,
        report_header_lines: list[str] | None = None,
    ) -> None:
        self.root = root
        self.root_real = os.path.realpath(str(root))
        self.interps = interps
        self.collect_ms = collect_ms
        self.n_units = n_units
        self.has_pinned_w0 = has_pinned_w0
        self.has_custom_sessionfinish = has_custom_sessionfinish
        self.has_conftest_report_header = has_conftest_report_header
        self.has_conftest_terminal_summary = has_conftest_terminal_summary
        self.report_header_lines = list(report_header_lines or ())
        self.can_reuse = can_reuse
        self.sym_cases = sym_cases
        self.direct_cases = direct_cases
        self.total_cases = total_cases
        self.eff_maxfail = eff_maxfail
        self.requested_workers = requested_workers
        self.collected_test_files = list(collected_test_files or ())
        self.collect_skipped_cases = [dict(tc) for tc in (collect_skipped_cases or ())]
        self.import_cov: dict[str, set[int]] = {k: set(v) for k, v in (import_cov or {}).items()}
        self.import_branches: dict[str, set[tuple[int, int]]] = {
            k: set(v) for k, v in (import_branches or {}).items()
        }
        self.collection_symbols: list[list[str]] = [list(p) for p in (collection_symbols or ())]
        self.collection_data_files: dict[str, tuple[int, int]] = dict(collection_data_files or {})
        self._retain_interps: set[int] = set()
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
        emit_test_cases: bool = False,
        reruns: int = 0,
        reruns_delay: float = 0.0,
        only_rerun: list[str] | None = None,
        snapshot_warn_unused: bool = False,
        snapshot_details: bool = False,
        maxfail: int | None = None,
        lf_active: bool = False,
        ff_active: bool = False,
        lf_nodeids: list[str] | None = None,
        has_async_tests: bool = False,
        capture_durations: bool = False,
        ignore_globs: list[str] | None = None,
        deselect: list[str] | None = None,
        basetemp: str | None = None,
        config_file: str | None = None,
        rootdir: str | None = None,
        disable_warnings: bool = False,
        import_mode: str | None = None,
        dist: str | None = None,
        plugins: list[str] | None = None,
        disable_plugin_autoload: bool = False,
        uses_hypothesis: bool | None = None,
        enable_cov: bool = False,
        cov_branch: bool = False,
        cov_sources: list[str] | None = None,
        cov_paths: list[list[str]] | tuple[tuple[str, ...], ...] | None = None,
        no_fast_asgi: bool = False,
        extra_cli_args: list[str] | None = None,
        replay_record: bool = False,
        async_io_concurrency: int = 1,
        hermetic_async_files: list[str] | None = None,
        cov_context: str | None = None,
        no_src_path: bool = False,
    ) -> tuple[SubInterpreterPlanPool | None, dict[str, Any] | None, str | None]:
        """Creates and boots `PEP 734` sub-interpreters with serialized `i0` initialization.
        Returns `(pool, collection_error_response, fallback_reason)`."""
        if _pep734_ci is None:
            return None, None, "concurrent.interpreters unavailable"

        t_boot0 = time.perf_counter()
        eff_import_mode = _resolve_effective_import_mode(
            root, import_mode, override_ini=override_ini, config_file=config_file
        )
        _configure_sys_path(
            root,
            import_mode=eff_import_mode,
            no_src_path=no_src_path,
            override_ini=override_ini,
            config_file=config_file,
        )
        so_incompat = _check_referenced_single_phase_cext(root, targets)
        if so_incompat is not None:
            return None, None, so_incompat
        _, _pre_pmeta = _discover_needed_plugins(
            root,
            inline_snapshot_mode=inline_snapshot_mode,
            has_empty_snapshot_call=has_empty_snapshot_call,
            uses_inline_snapshot=uses_inline_snapshot,
            snapshot_update=snapshot_update,
            snapshot_warn_unused=snapshot_warn_unused,
            snapshot_details=snapshot_details,
            has_async_tests=has_async_tests,
            override_ini=override_ini,
            config_file=config_file,
            cli_plugins=plugins,
            disable_plugin_autoload=disable_plugin_autoload,
            benchmark_disable=benchmark_disable,
            benchmark_skip=benchmark_skip,
            benchmark_only=benchmark_only,
        )
        _iso_reason = _pre_pmeta.get("process_isolation_reason")
        if _iso_reason:
            return None, None, str(_iso_reason)

        _prewarm_main_cext_imports()

        host_dir = str(Path(__file__).resolve().parent)
        base_paths = [p for p in sys.path if isinstance(p, str) and p != host_dir]
        forwarded_sys_path = tuple([*base_paths, host_dir])
        boot_q = _pep734_ci.create_queue()
        eff_dist = _resolve_effective_dist(root, dist, override_ini=override_ini, config_file=config_file)
        target_workers = 1 if eff_dist == "no" else max(1, n_workers)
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
            "_ryjin_ignore_globs": tuple(ignore_globs or ()),
            "_ryjin_deselect": tuple(deselect or ()),
            "_ryjin_basetemp": basetemp,
            "_ryjin_config_file": config_file,
            "_ryjin_rootdir": rootdir,
            "_ryjin_disable_warnings": bool(disable_warnings),
            "_ryjin_import_mode": import_mode,
            "_ryjin_dist": eff_dist,
            "_ryjin_plugins": tuple(plugins or ()),
            "_ryjin_disable_plugin_autoload": bool(disable_plugin_autoload),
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
            "_ryjin_no_src_path": bool(no_src_path),
            "_ryjin_has_empty_snapshot_call": has_empty_snapshot_call,
            "_ryjin_uses_inline_snapshot": uses_inline_snapshot,
            "_ryjin_snapshot_update": snapshot_update,
            "_ryjin_emit_test_cases": emit_test_cases,
            "_ryjin_reruns": int(reruns),
            "_ryjin_reruns_delay": float(reruns_delay),
            "_ryjin_only_rerun": tuple(only_rerun or ()),
            "_ryjin_snapshot_warn_unused": snapshot_warn_unused,
            "_ryjin_snapshot_details": snapshot_details,
            "_ryjin_maxfail": maxfail,
            "_ryjin_lf_active": bool(lf_active),
            "_ryjin_ff_active": bool(ff_active),
            "_ryjin_lf_nodeids": tuple(lf_nodeids or ()),
            "_ryjin_has_async_tests": bool(has_async_tests),
            "_ryjin_capture_durations": bool(capture_durations),
            "_ryjin_uses_hypothesis": uses_hypothesis,
            "_ryjin_enable_cov": bool(enable_cov),
            "_ryjin_cov_branch": bool(cov_branch),
            "_ryjin_cov_sources": tuple(cov_sources or ()),
            "_ryjin_cov_paths": tuple(tuple(g) for g in (cov_paths or ())),
            "_ryjin_no_fast_asgi": bool(no_fast_asgi),
            "_ryjin_extra_cli_args": tuple(extra_cli_args or ()),
            "_ryjin_replay_record": bool(replay_record),
            "_ryjin_async_io_concurrency": max(1, int(async_io_concurrency or 1)),
            "_ryjin_hermetic_async_files": tuple(hermetic_async_files or ()),
            "_ryjin_cov_context": cov_context,
            "_ryjin_boot_q": boot_q,
        }

        def _discard_interp(it: Any, retain: bool) -> None:
            if retain:
                # Retain interpreters that imported `_time_machine` so its teardown never aborts the daemon.
                _DEAD_SUBINTERPRETERS.append(it)
            else:
                try:
                    it.close()
                except Exception:
                    pass

        try:
            # Serialize initial sub-interpreter imports (`i0` before `i1..i_{W-1}`).
            i0 = _create_pep734_subinterpreter()
            interps.append(i0)
            i0.prepare_main(
                _ryjin_wid=0,
                _ryjin_preloaded_cexts=_collect_preloaded_cext_modules(),
                **common_boot_kw,
            )
            i0.exec(_SUBINTERP_BOOT_SNIPPET)
            meta0 = json.loads(boot_q.get())
            if not meta0.get("ok", False):
                retain0 = bool(meta0.get("retain_unclosed", False))
                for it in interps:
                    _discard_interp(it, retain0)
                if "usage_error" in meta0:
                    return None, {"ok": False, "usage_error": str(meta0["usage_error"])}, None
                return None, None, f"{meta0.get('exc_type')}: {meta0.get('error')}"
            if meta0.get("collection_failed", False):
                retain0 = bool(meta0.get("retain_unclosed", False))
                for it in interps:
                    _discard_interp(it, retain0)
                return None, _build_collection_error_response(
                    backend_label="pep734-subinterp",
                    raw_failures=list(meta0.get("collect_failures") or ()),
                    collect_ms=float(meta0["collect_ms"]),
                    root_real=os.path.realpath(str(root)),
                    llm=False,
                    llm_full_tb=False,
                    include_snapshot_updates=False,
                ), None

            n_units = int(meta0["n_units"])
            has_pinned_w0 = bool(meta0["has_pinned_w0"])
            needed_workers = (
                1
                if bool(meta0.get("cap_workers_one", False))
                else max(1, min(target_workers, max(1, n_units + (1 if has_pinned_w0 else 0))))
            )
            if needed_workers > 1:
                rest_interps: list[Any] = []
                for _ in range(1, needed_workers):
                    iw = _create_pep734_subinterpreter()
                    interps.append(iw)
                    rest_interps.append(iw)

                boot_errs: list[str] = []

                def _boot_worker(iw: Any, wid: int) -> None:
                    try:
                        iw.prepare_main(_ryjin_wid=wid, _ryjin_preloaded_cexts=(), **common_boot_kw)
                        iw.exec(_SUBINTERP_BOOT_SNIPPET)
                    except BaseException as exc:
                        boot_errs.append(f"{type(exc).__name__}: {exc}")

                boot_threads = [
                    threading.Thread(target=_boot_worker, args=(iw, wid), daemon=True)
                    for wid, iw in enumerate(rest_interps, start=1)
                ]
                for bt in boot_threads:
                    bt.start()
                for bt in boot_threads:
                    bt.join()
                if boot_errs:
                    for it in interps:
                        _discard_interp(it, False)
                    return None, None, "; ".join(boot_errs)
                worker_metas = [json.loads(boot_q.get()) for _ in rest_interps]
                bad_metas = [m for m in worker_metas if not m.get("ok", False)]
                if bad_metas:
                    retain_by_wid = {
                        int(m.get("wid", -1)): bool(m.get("retain_unclosed", False))
                        for m in worker_metas
                    }
                    for wid_i, it in enumerate(interps):
                        _discard_interp(it, retain_by_wid.get(wid_i, False))
                    first_bad = bad_metas[0]
                    if "usage_error" in first_bad:
                        return None, {"ok": False, "usage_error": str(first_bad["usage_error"])}, None
                    return None, None, f"{first_bad.get('exc_type')}: {first_bad.get('error')}"

            boot_ms = round((time.perf_counter() - t_boot0) * 1000.0, 2)
            imp_cov_0 = {
                str(k): {int(x) for x in v}
                for k, v in (meta0.get("import_cov") or {}).items()
            }
            imp_br_0 = {
                str(k): {(int(a[0]), int(a[1])) for a in v if isinstance(a, list) and len(a) == 2}
                for k, v in (meta0.get("import_branches") or {}).items()
            }
            col_data_0 = {
                str(k): (int(v[0]), int(v[1]))
                for k, v in (meta0.get("collection_data_files") or {}).items()
                if isinstance(v, list) and len(v) == 2
            }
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
                total_cases=int(meta0.get("total_cases", 0)),
                eff_maxfail=int(meta0.get("eff_maxfail", 0)),
                requested_workers=target_workers,
                collected_test_files=list(meta0.get("collected_test_files") or ()),
                import_cov=imp_cov_0,
                import_branches=imp_br_0,
                collection_symbols=list(meta0.get("collection_symbols") or ()),
                collection_data_files=col_data_0,
                collect_skipped_cases=list(meta0.get("collect_skipped_cases") or ()),
                has_conftest_report_header=bool(meta0.get("has_conftest_report_header", False)),
                has_conftest_terminal_summary=bool(meta0.get("has_conftest_terminal_summary", False)),
                report_header_lines=list(meta0.get("report_header_lines") or ()),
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
        emit_test_cases: bool = False,
        reruns: int = 0,
        reruns_delay: float = 0.0,
        only_rerun: list[str] | None = None,
        snapshot_warn_unused: bool = False,
        snapshot_details: bool = False,
        cov_sources: list[str] | None = None,
        cov_paths: list[list[str]] | tuple[tuple[str, ...], ...] | None = None,
        emit_progress: Any = None,
        plan_hit: bool = False,
        prev_lastfailed: list[str] | None = None,
        expect_red: bool = False,
        capture_durations: bool = False,
        durations_n: int | None = None,
        durations_min: float = 0.005,
        cov_branch: bool = False,
        no_fast_asgi: bool = False,
        subproc_zygote_cfg: dict[str, Any] | None = None,
        replay_record: bool = False,
        subproc_zygote_mgr: Any = None,
        async_io_concurrency: int = 1,
        hermetic_async_files: list[str] | None = None,
        cov_context: str | None = None,
    ) -> dict[str, Any]:
        assert _pep734_ci is not None
        active_interps = list(self.interps)
        n_active = len(active_interps)

        if self.n_units == 0 and not self.has_pinned_w0:
            _safe_emit(
                emit_progress,
                {
                    "phase": "collected",
                    "total": 0,
                    "workers": 1,
                    "backend": "pep734-subinterp",
                    "plan_hit": plan_hit,
                },
            )
            header_lines_0 = list(self.report_header_lines)
            summary_lines_0: list[str] = []
            if active_interps and (
                self.has_conftest_terminal_summary
                or (self.has_conftest_report_header and plan_hit)
            ):
                sum_q0 = _pep734_ci.create_queue()
                active_interps[0].prepare_main(
                    _ryjin_sum_q=sum_q0,
                    _ryjin_summary_args=json.dumps({
                        "refresh_header": bool(self.has_conftest_report_header and plan_hit),
                        "run_summary": bool(self.has_conftest_terminal_summary),
                        "unconfigure": False,
                        "passed": 0,
                        "failed": 0,
                        "skipped": 0,
                        "failures": [],
                    }),
                )
                active_interps[0].exec(_SUBINTERP_SUMMARY_SNIPPET)
                smeta0 = json.loads(sum_q0.get())
                if smeta0.get("ok", False):
                    if self.has_conftest_report_header and plan_hit:
                        header_lines_0 = list(smeta0.get("header") or ())
                    summary_lines_0 = list(smeta0.get("summary") or ())
            if finalize_and_close and not process_exiting:
                self.close()
            cov_file_lines_0 = _normalize_cov_hits(self.import_cov, self.root_real, cov_sources, cov_paths) if enable_cov else {}
            branch_arcs_0 = (
                _normalize_branch_arcs(self.import_branches, self.root_real, cov_sources, cov_paths)
                if (enable_cov and cov_branch)
                else {}
            )
            cov_resolved_0 = _collect_cov_resolved_sources(self.root_real, cov_sources, cov_paths) if enable_cov else {}
            return {
                "ok": True,
                "backend_used": "pep734-subinterp",
                "workers_used": 1,
                "passed": 0,
                "failed": 0,
                "skipped": 0,
                "failures": [],
                "probes": [],
                "snapshot_updates": [],
                "cov_files_hit": len(cov_file_lines_0),
                "cov_lines_hit": sum(len(v) for v in cov_file_lines_0.values()),
                "cov_file_lines": cov_file_lines_0,
                "branch_arcs": branch_arcs_0,
                "cov_resolved_sources": cov_resolved_0,
                "dyn_reach": {},
                "file_durations_ms": {},
                "reruns": 0,
                "flaky": 0,
                "test_cases": [dict(tc) for tc in self.collect_skipped_cases] if emit_test_cases else [],
                "collect_ms": self.collect_ms,
                "exec_ms": 0.0,
                "sym_cases": 0,
                "direct_cases": 0,
                "maxfail_reached": False,
                "cleared_lastfailed": [],
                "phase_durations": [],
                "hidden_durations": 0,
                "replay_capsules": [],
                "replay_collection_symbols": list(self.collection_symbols),
                "report_header_lines": header_lines_0,
                "terminal_summary_lines": summary_lines_0,
            }

        _safe_emit(
            emit_progress,
            {
                "phase": "collected",
                "total": self.total_cases,
                "workers": n_active,
                "backend": "pep734-subinterp",
                "plan_hit": plan_hit,
            },
        )
        t_exec0 = time.perf_counter()
        work_q = _pep734_ci.create_queue()
        res_q = _pep734_ci.create_queue()
        eff_maxfail = self.eff_maxfail
        abort_buf = bytearray(8)
        abort_mv = memoryview(abort_buf)
        fail_count_q: Any = None
        if eff_maxfail > 0:
            fail_count_q = _pep734_ci.create_queue()
            fail_count_q.put(0)
        prev_lf_tup = tuple(prev_lastfailed or ())
        prog_q: Any = None
        prog_thread: threading.Thread | None = None
        if emit_progress is not None:
            prog_q = _pep734_ci.create_queue()

            def _consume_prog() -> None:
                while True:
                    try:
                        raw = prog_q.get()
                    except Exception:
                        break
                    if raw is None:
                        break
                    try:
                        ev = json.loads(raw) if isinstance(raw, str) else raw
                        if isinstance(ev, dict):
                            _safe_emit(emit_progress, ev)
                    except Exception:
                        pass

            prog_thread = threading.Thread(target=_consume_prog, daemon=True)
            prog_thread.start()

        for idx in range(self.n_units):
            work_q.put(idx)
        for _ in range(n_active):
            work_q.put(-1)

        worker_errors: list[str] = []
        merged_cov: dict[str, set[int]] = (
            {k: set(v) for k, v in self.import_cov.items()} if enable_cov else {}
        )
        merged_branches: dict[str, set[tuple[int, int]]] = (
            {k: set(v) for k, v in self.import_branches.items()} if (enable_cov and cov_branch) else {}
        )
        merged_dyn_reach: dict[str, set[str]] = {}
        merged_durations: dict[str, float] = {}
        max_worker_exec_ms = 0.0
        all_probes: list[dict[str, Any]] = []
        all_snapshot_updates: list[dict[str, Any]] = []
        all_test_cases: list[dict[str, Any]] = []
        all_phase_durs: list[list[Any]] = []
        all_replay_capsules: list[dict[str, Any]] = []
        tot_hidden_durs = 0
        tot_pass = 0
        tot_skip = 0
        tot_reruns = 0
        tot_flaky = 0
        all_failures: list[dict[str, Any]] = []
        any_maxfail = False
        session_exit_code: int | None = None
        session_exit_reason: str | None = None
        merged_cleared_lf: set[str] = set()
        cov_sources_tup = tuple(cov_sources or ())
        cov_paths_tup = tuple(tuple(g) for g in (cov_paths or ()))

        orig_cap_env = {k: os.environ.get(k) for k in _WORKER_THREAD_CAP_KEYS} if self.requested_workers > 1 else None
        if self.requested_workers > 1:
            _apply_worker_thread_caps(self.requested_workers)

        spool_env = _SubprocessSpoolEnv(
            self.root_real,
            enable_cov=enable_cov,
            active=(enable_cov or track_dyn_reach),
            cov_branch=cov_branch,
            cov_paths=cov_paths_tup,
            cov_sources=cov_sources_tup,
        )
        run_uid = uuid.uuid4().hex
        timed_out_flag = False
        run_tmp = tempfile.mkdtemp(prefix=f"ryjin_run_{os.getpid()}_")
        _HOST_CTX.active_tmp_dirs.add(run_tmp)
        active_status_paths = {
            w: os.path.join(run_tmp, f"active_w{w}.txt") for w in range(n_active)
        }
        tc_stream_paths = {
            w: (os.path.join(run_tmp, f"tc_w{w}.jsonl") if emit_test_cases else None)
            for w in range(n_active)
        }
        _HOST_CTX.active_status_paths.update(active_status_paths)
        try:
            if subproc_zygote_mgr is not None:
                subproc_zygote_mgr.start_control_loop()
            with spool_env:
                def _drive(interp: Any, wid: int) -> None:
                    try:
                        interp.prepare_main(
                            _ryjin_wid=wid,
                            _ryjin_req_workers=self.requested_workers,
                            _ryjin_run_uid=run_uid,
                            _ryjin_work_q=work_q,
                            _ryjin_res_q=res_q,
                            _ryjin_use_cov=enable_cov,
                            _ryjin_cov_branch=bool(cov_branch),
                            _ryjin_no_fast_asgi=bool(no_fast_asgi),
                            _ryjin_subproc_zygote_cfg_json=(
                                json.dumps(subproc_zygote_cfg) if subproc_zygote_cfg is not None else ""
                            ),
                            _ryjin_replay_record=bool(replay_record),
                            _ryjin_async_io_concurrency=max(1, int(async_io_concurrency or 1)),
                            _ryjin_hermetic_async_files=tuple(hermetic_async_files or ()),
                            _ryjin_cov_context=cov_context,
                            _ryjin_active_status_path=active_status_paths[wid],
                            _ryjin_tc_stream_path=tc_stream_paths[wid],
                            _ryjin_track_dyn_reach=track_dyn_reach,
                            _ryjin_llm=llm,
                            _ryjin_llm_full_tb=llm_full_tb,
                            _ryjin_locals=capture_locals,
                            _ryjin_probes=tuple(probes or ()),
                            _ryjin_probe_vars=tuple(probe_vars or ()),
                            _ryjin_max_hits=int(max_hits),
                            _ryjin_snapshot_update=bool(snapshot_update),
                            _ryjin_emit_test_cases=bool(emit_test_cases),
                            _ryjin_cov_sources=cov_sources_tup,
                            _ryjin_cov_paths=cov_paths_tup,
                            _ryjin_prog_q=prog_q,
                            _ryjin_maxfail=eff_maxfail,
                            _ryjin_abort_mv=abort_mv,
                            _ryjin_fail_q=fail_count_q,
                            _ryjin_prev_lastfailed=prev_lf_tup,
                            _ryjin_expect_red=bool(expect_red),
                            _ryjin_capture_durations=bool(capture_durations),
                            _ryjin_durations_n=durations_n,
                            _ryjin_durations_min=float(durations_min),
                        )
                        interp.exec(_SUBINTERP_RUN_SNIPPET)
                    except BaseException as exc:
                        err_secrets = _collect_exc_secret_values(exc, self.root_real)
                        worker_errors.append(
                            _scrub_secrets_in_text(
                                f"subinterp[{wid}] failed: {exc}\n{traceback.format_exc()}",
                                err_secrets,
                            )
                        )

                threads = [
                    threading.Thread(target=_drive, args=(interp, wid), daemon=True)
                    for wid, interp in enumerate(active_interps)
                ]
                for wid, t in enumerate(threads):
                    _HOST_CTX.active_worker_threads[wid] = t
                for t in threads:
                    t.start()

                deadline = (time.monotonic() + max(0.0, timeout_sec)) if timeout_sec is not None else None
                if deadline is None and _HOST_CTX.lifeline_fd < 0:
                    for t in threads:
                        t.join()
                else:
                    step = 0.001
                    while True:
                        alive = [t for t in threads if t.is_alive()]
                        if not alive:
                            break
                        if _check_lifeline_eof():
                            _terminate_and_cleanup_host(signal.SIGTERM, "parent terminated")
                        if deadline is not None:
                            rem = deadline - time.monotonic()
                            if rem <= 0.0:
                                timed_out_flag = True
                                break
                            wait_dt = min(step, rem)
                        else:
                            wait_dt = step
                        alive[0].join(timeout=wait_dt)
                        if step < 0.02:
                            step = min(0.02, step * 2.0)

                if timed_out_flag:
                    now_to = time.time()
                    unfinished_info: list[tuple[int, str | None, float | None]] = []
                    for wid, t in enumerate(threads):
                        if t.is_alive():
                            nid, el = _read_active_worker_status(active_status_paths[wid], now_to)
                            unfinished_info.append((wid, nid, el))
                    p_pass = 0
                    p_skip = 0
                    p_reruns = 0
                    p_flaky = 0
                    p_fails: list[dict[str, Any]] = []
                    p_tcs: list[dict[str, Any]] = []
                    finished_wids: set[int] = set()
                    while True:
                        try:
                            raw_part = res_q.get_nowait()
                        except Exception:
                            break
                        try:
                            part = pickle.loads(raw_part)
                            finished_wids.add(int(part.get("wid", -1)))
                            p_pass += int(part["passed"])
                            p_skip += int(part["skipped"])
                            p_reruns += int(part.get("reruns", 0))
                            p_flaky += int(part.get("flaky", 0))
                            p_fails.extend(part.get("failures") or ())
                            p_tcs.extend(part.get("test_cases") or ())
                        except Exception:
                            pass
                    if emit_test_cases:
                        for wid, _nid, _el in unfinished_info:
                            if wid in finished_wids:
                                continue
                            up, us, uf, utcs = _read_partial_worker_test_cases(tc_stream_paths[wid])
                            p_pass += up
                            p_skip += us
                            p_fails.extend(uf)
                            p_tcs.extend(utcs)
                    return _make_timeout_response(
                        backend_label="pep734-subinterp",
                        actual_workers=n_active,
                        timeout_sec=float(timeout_sec or 0.0),
                        collect_ms=self.collect_ms,
                        t_exec0=t_exec0,
                        sym_cases=self.sym_cases,
                        direct_cases=self.direct_cases,
                        force_daemon_exit=True,
                        unfinished_workers=unfinished_info,
                        root_real=self.root_real,
                        emit_test_cases=emit_test_cases,
                        partial_passed=p_pass,
                        partial_skipped=p_skip,
                        partial_failures=p_fails,
                        partial_test_cases=p_tcs,
                        partial_reruns=p_reruns,
                        partial_flaky=p_flaky,
                    )

                if worker_errors:
                    if finalize_and_close and not process_exiting:
                        self.close()
                    raise RuntimeError("\n".join(worker_errors))

                for _ in range(n_active):
                    part = pickle.loads(res_q.get())
                    if part.get("abandoned_timeout_thread"):
                        self._retain_interps.add(int(part.get("wid", -1)))
                    tot_pass += int(part["passed"])
                    tot_skip += int(part["skipped"])
                    tot_reruns += int(part.get("reruns", 0))
                    tot_flaky += int(part.get("flaky", 0))
                    any_maxfail = any_maxfail or bool(part.get("maxfail_reached", False))
                    if session_exit_code is None and part.get("session_exit_code") is not None:
                        session_exit_code = int(part["session_exit_code"])
                        session_exit_reason = part.get("session_exit_reason")
                    merged_cleared_lf.update(part.get("cleared_lastfailed") or ())
                    all_failures.extend(part["failures"])
                    for fn, lines in part["cov"].items():
                        merged_cov.setdefault(fn, set()).update(lines)
                    for fn, arcs in (part.get("branch_arcs") or {}).items():
                        merged_branches.setdefault(fn, set()).update(arcs)
                    for mod_rel, tset in (part.get("dyn_reach") or {}).items():
                        merged_dyn_reach.setdefault(mod_rel, set()).update(tset)
                    fdurs = part.get("file_durations_ms") or {}
                    w_exec_ms = sum(
                        float(ms)
                        for k, ms in fdurs.items()
                        if not str(k).startswith(("fn::", "node::", "xgroup::"))
                    )
                    if w_exec_ms > max_worker_exec_ms:
                        max_worker_exec_ms = w_exec_ms
                    for frel, ms in fdurs.items():
                        merged_durations[frel] = merged_durations.get(frel, 0.0) + float(ms)
                    all_probes.extend(part.get("probes") or ())
                    all_snapshot_updates.extend(part.get("snapshot_updates") or ())
                    all_test_cases.extend(part.get("test_cases") or ())
                    all_phase_durs.extend(part.get("phase_durations") or ())
                    all_replay_capsules.extend(part.get("replay_capsules") or ())
                    tot_hidden_durs += int(part.get("hidden_durations", 0))

                # Run custom `pytest_sessionfinish` hooks sequentially after worker threads join.
                need_summary_step = bool(
                    active_interps
                    and (
                        self.has_conftest_terminal_summary
                        or (self.has_conftest_report_header and plan_hit)
                    )
                )
                if finalize_and_close and self.has_custom_sessionfinish:
                    fin_q = _pep734_ci.create_queue()
                    for idx_iw, iw in enumerate(active_interps):
                        iw.prepare_main(
                            _ryjin_fin_q=fin_q,
                            _ryjin_unconfigure=not (idx_iw == 0 and need_summary_step),
                        )
                        iw.exec(_SUBINTERP_FINALIZE_SNIPPET)
                        fmeta = json.loads(fin_q.get())
                        if not fmeta.get("ok", True):
                            all_failures.append(
                                _make_sessionfinish_failure(
                                    fmeta.get("error", "pytest_sessionfinish failed")
                                )
                            )

                header_lines = list(self.report_header_lines)
                summary_lines: list[str] = []
                if need_summary_step:
                    sum_q = _pep734_ci.create_queue()
                    active_interps[0].prepare_main(
                        _ryjin_sum_q=sum_q,
                        _ryjin_summary_args=json.dumps({
                            "refresh_header": bool(self.has_conftest_report_header and plan_hit),
                            "run_summary": bool(self.has_conftest_terminal_summary),
                            "unconfigure": bool(finalize_and_close and self.has_custom_sessionfinish),
                            "passed": tot_pass,
                            "failed": len(all_failures),
                            "skipped": tot_skip,
                            "failures": all_failures,
                        }),
                    )
                    active_interps[0].exec(_SUBINTERP_SUMMARY_SNIPPET)
                    smeta = json.loads(sum_q.get())
                    if smeta.get("ok", False):
                        if self.has_conftest_report_header and plan_hit:
                            header_lines = list(smeta.get("header") or ())
                        summary_lines = list(smeta.get("summary") or ())

                spool_env.merge_into(merged_cov, merged_dyn_reach, merged_branches if cov_branch else None)
        finally:
            _HOST_CTX.active_worker_threads.clear()
            for wid in active_status_paths:
                _HOST_CTX.active_status_paths.pop(wid, None)
            _HOST_CTX.active_tmp_dirs.discard(run_tmp)
            shutil.rmtree(run_tmp, ignore_errors=True)
            if orig_cap_env is not None:
                for ck, cv in orig_cap_env.items():
                    if cv is None:
                        os.environ.pop(ck, None)
                    else:
                        os.environ[ck] = cv
            if not timed_out_flag and abort_mv is not None:
                try:
                    abort_mv.release()
                except BufferError:
                    pass
            if prog_q is not None:
                try:
                    prog_q.put(None)
                except Exception:
                    pass
            if prog_thread is not None:
                prog_thread.join(timeout=5.0)
            if subproc_zygote_mgr is not None:
                subproc_zygote_mgr.stop_control_loop()

        if finalize_and_close and not process_exiting:
            self.close()

        cov_file_lines = _normalize_cov_hits(merged_cov, self.root_real, cov_sources_tup, cov_paths_tup) if enable_cov else {}
        branch_arcs_out = (
            _normalize_branch_arcs(merged_branches, self.root_real, cov_sources_tup, cov_paths_tup)
            if (enable_cov and cov_branch)
            else {}
        )
        cov_resolved_out = _collect_cov_resolved_sources(self.root_real, cov_sources_tup, cov_paths_tup) if enable_cov else {}
        dyn_reach_out = _normalize_dyn_reach(merged_dyn_reach)
        probes_out = _finalize_probes(all_probes, max_hits)
        durations_out = {k: round(v, 2) for k, v in sorted(merged_durations.items())}
        if os.environ.get("RYJIN_BENCH_METRICS") == "1":
            try:
                bm_dir = Path(self.root_real) / ".ryjin_cache"
                bm_dir.mkdir(parents=True, exist_ok=True)
                (bm_dir / "bench_metrics.json").write_text(
                    json.dumps({"max_worker_exec_ms": round(max_worker_exec_ms, 2)}),
                    encoding="utf-8",
                )
            except OSError:
                pass
        exec_ms = round((time.perf_counter() - t_exec0) * 1000.0, 2)
        maxfail_reached = any_maxfail or (eff_maxfail > 0 and len(all_failures) >= eff_maxfail)
        res_sub = {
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
            "branch_arcs": branch_arcs_out,
            "cov_resolved_sources": cov_resolved_out,
            "dyn_reach": dyn_reach_out,
            "file_durations_ms": durations_out,
            "reruns": tot_reruns,
            "flaky": tot_flaky,
            "test_cases": all_test_cases,
            "collect_ms": self.collect_ms,
            "exec_ms": exec_ms,
            "sym_cases": self.sym_cases,
            "direct_cases": self.direct_cases,
            "maxfail_reached": bool(maxfail_reached),
            "cleared_lastfailed": sorted(merged_cleared_lf),
            "collected_test_files": list(self.collected_test_files),
            "phase_durations": all_phase_durs,
            "hidden_durations": tot_hidden_durs,
            "replay_capsules": all_replay_capsules,
            "replay_collection_symbols": list(self.collection_symbols),
            "report_header_lines": header_lines,
            "terminal_summary_lines": summary_lines,
        }
        if session_exit_code is not None:
            res_sub["session_exit_code"] = session_exit_code
            if session_exit_reason:
                res_sub["session_exit_reason"] = session_exit_reason
        return res_sub

    def close(self) -> None:
        if self.closed:
            return
        self.closed = True
        for wid, it in enumerate(self.interps):
            if wid in self._retain_interps:
                _DEAD_SUBINTERPRETERS.append(it)
                continue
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
    """Use isolated spawned subprocess workers when requested, when `os.fork` is unsafe/absent,
    when CUDA is initialized in PyTorch, or when an unclosed sub-interpreter is retained."""
    if requested_backend == "spawn" or bool(_DEAD_SUBINTERPRETERS) or _torch_cuda_initialized():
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


def _read_exact_buf(conn: socket.socket, buf: bytearray, n: int) -> bytes:
    while len(buf) < n:
        chunk = conn.recv(min(4096, n - len(buf)))
        if not chunk:
            raise EOFError("spawn worker disconnected")
        buf.extend(chunk)
    out = bytes(buf[:n])
    del buf[:n]
    return out


def _run_rtl_finishers_with_cov(
    finishers: list[Any],
    *,
    root_real: str,
    enable_cov: bool,
    cov_sources: list[str] | tuple[str, ...] | None,
    cov_paths: list[list[str]] | tuple[tuple[str, ...], ...] | None,
    cov_branch: bool,
    merged_cov: dict[str, set[int]],
    merged_branches: dict[str, set[tuple[int, int]]],
) -> None:
    if not finishers:
        return
    fin_ctrl: _ScopedCoverageController | None = None
    if enable_cov:
        fin_ctrl = _ScopedCoverageController(
            root_real=root_real,
            cov_sources=list(cov_sources or ()),
            enable_cov=True,
            track_dyn_reach=False,
            active_test_rel=[""],
            cov_hits=merged_cov,
            dyn_reach={},
            track_project_hit=False,
            cov_branch=cov_branch,
            branch_arcs=merged_branches,
            cov_paths=cov_paths,
        )
        fin_ctrl.install()
    try:
        for _rtl_fin in finishers:
            try:
                _rtl_fin()
            except Exception:
                pass
    finally:
        if fin_ctrl is not None:
            fin_ctrl.uninstall()


def _finish_runtestloop_handled_plan(
    plan: dict[str, Any],
    *,
    root_real: str,
    backend_label: str,
    enable_cov: bool,
    cov_branch: bool,
    emit_test_cases: bool,
    emit_progress: Any = None,
    plan_hit: bool = False,
    llm: bool = False,
    llm_full_tb: bool = False,
    cov_sources: list[str] | tuple[str, ...] | None = None,
    cov_paths: list[list[str]] | tuple[tuple[str, ...], ...] | None = None,
) -> dict[str, Any]:
    t0 = time.perf_counter()
    cfg = plan["cfg"]
    sess = plan["sess"]
    report_header_lines = list(plan.get("report_header_lines") or ())
    failures = [dict(f) for f in (plan.get("runtestloop_failures") or ())]
    if llm and not llm_full_tb:
        for f in failures:
            f["longrepr"] = _format_llm_longrepr_text(str(f.get("longrepr") or ""), root_real)
    tr = cfg.pluginmanager.get_plugin("terminalreporter")
    if tr is not None:
        cfg.pluginmanager.unregister(tr)
    failed_count = max(int(getattr(sess, "testsfailed", 0) or 0), len(failures))
    exitstatus = 1 if failed_count else 0
    try:
        cfg.hook.pytest_sessionfinish(session=sess, exitstatus=exitstatus)
    except BaseException as exc:
        if _is_pytest_usage_error(exc):
            _safe_unconfigure(cfg)
            return {"ok": False, "usage_error": str(exc)}
        if isinstance(exc, (KeyboardInterrupt, SystemExit)):
            _safe_unconfigure(cfg)
            raise
        sess.testsfailed = int(getattr(sess, "testsfailed", 0) or 0) + 1
        tb_txt = _scrub_secrets_in_text(
            traceback.format_exc(),
            _collect_exc_secret_values(exc, root_real),
        )
        if llm and not llm_full_tb:
            tb_txt = _format_llm_longrepr_text(tb_txt, root_real)
        failures.append({"node_id": "<pytest_sessionfinish>", "longrepr": tb_txt})
        failed_count = max(int(getattr(sess, "testsfailed", 0) or 0), len(failures))
        exitstatus = 1
    else:
        failed_count = max(int(getattr(sess, "testsfailed", 0) or 0), len(failures))
        exitstatus = 1 if failed_count else 0
    terminal_summary_lines = _collect_terminal_summary_lines(
        cfg,
        root_real,
        passed=0,
        failed=failed_count,
        skipped=0,
        failures=failures,
        exitstatus=exitstatus,
    )
    _safe_unconfigure(cfg)
    _safe_emit(
        emit_progress,
        {
            "phase": "collected",
            "total": 0,
            "workers": 1,
            "backend": backend_label,
            "plan_hit": plan_hit,
        },
    )
    cov_lines_0 = _normalize_cov_hits(plan.get("import_cov") or {}, root_real, cov_sources, cov_paths) if enable_cov else {}
    br_arcs_0 = (
        _normalize_branch_arcs(plan.get("import_branches") or {}, root_real, cov_sources, cov_paths)
        if (enable_cov and cov_branch)
        else {}
    )
    cov_resolved_0 = _collect_cov_resolved_sources(root_real, cov_sources, cov_paths) if enable_cov else {}
    n_items = len(getattr(sess, "items", ()) or ())
    return {
        "ok": True,
        "runtestloop_handled": True,
        "backend_used": backend_label,
        "workers_used": 1,
        "collected": n_items,
        "selected": n_items,
        "executed": 0,
        "passed": 0,
        "failed": failed_count,
        "skipped": 0,
        "failures": failures,
        "probes": [],
        "snapshot_updates": [],
        "cov_files_hit": len(cov_lines_0),
        "cov_lines_hit": sum(len(v) for v in cov_lines_0.values()),
        "cov_file_lines": cov_lines_0,
        "branch_arcs": br_arcs_0,
        "cov_resolved_sources": cov_resolved_0,
        "dyn_reach": {},
        "file_durations_ms": {},
        "reruns": 0,
        "flaky": 0,
        "test_cases": [dict(tc) for tc in (plan.get("collect_skipped_cases") or ())] if emit_test_cases else [],
        "collect_ms": plan["collect_ms"],
        "exec_ms": round((time.perf_counter() - t0) * 1000.0, 2),
        "sym_cases": 0,
        "direct_cases": 0,
        "maxfail_reached": False,
        "cleared_lastfailed": [],
        "collected_test_files": list(plan.get("collected_test_files") or ()),
        "report_header_lines": report_header_lines,
        "terminal_summary_lines": terminal_summary_lines,
    }


def _execute_plan_spawned(
    root: Path,
    plan: dict[str, Any],
    opts: dict[str, Any],
    backend_label: str = "spawn",
    emit_progress: Any = None,
    plan_hit: bool = False,
) -> dict[str, Any]:
    """Execute a collected plan across isolated spawned Python worker subprocesses."""
    t_exec0 = time.perf_counter()
    root_real = os.path.realpath(str(root))
    global _COLLECTED_TEST_RELS
    _COLLECTED_TEST_RELS = set(plan.get("collected_test_files") or ())
    if plan["collection_failed"]:
        cfg = plan["cfg"]
        sess = plan["sess"]
        tr = cfg.pluginmanager.get_plugin("terminalreporter")
        if tr is not None:
            cfg.pluginmanager.unregister(tr)
        cfg.hook.pytest_sessionfinish(session=sess, exitstatus=1)
        cfg._ensure_unconfigure()
        return _build_collection_error_response(
            backend_label=backend_label,
            raw_failures=list(plan.get("collect_failures") or ()),
            collect_ms=float(plan["collect_ms"]),
            root_real=root_real,
            llm=bool(opts.get("llm", False)),
            llm_full_tb=bool(opts.get("llm_full_tb", False)),
        )
    if plan.get("runtestloop_handled"):
        return _finish_runtestloop_handled_plan(
            plan,
            root_real=root_real,
            backend_label=backend_label,
            enable_cov=bool(opts.get("enable_cov", False)),
            cov_branch=bool(opts.get("cov_branch", False)),
            emit_test_cases=bool(opts.get("emit_test_cases", False)),
            emit_progress=emit_progress,
            plan_hit=plan_hit,
            llm=bool(opts.get("llm", False)),
            llm_full_tb=bool(opts.get("llm_full_tb", False)),
            cov_sources=opts.get("cov_sources"),
            cov_paths=opts.get("cov_paths"),
        )

    cfg = plan["cfg"]
    sess = plan["sess"]
    all_items = plan["all_items"]
    units = plan["units"]
    pinned_w0 = plan["pinned_w0"]
    report_header_lines = list(plan.get("report_header_lines") or ())
    tr = cfg.pluginmanager.get_plugin("terminalreporter")
    if tr is not None:
        cfg.pluginmanager.unregister(tr)
    _run_rtl_finishers_with_cov(
        list(plan.pop("rtl_wrapper_finishers", ())),
        root_real=root_real,
        enable_cov=bool(opts.get("enable_cov", False)),
        cov_sources=opts.get("cov_sources"),
        cov_paths=opts.get("cov_paths"),
        cov_branch=bool(opts.get("cov_branch", False)),
        merged_cov=plan.setdefault("import_cov", {}),
        merged_branches=plan.setdefault("import_branches", {}),
    )
    cfg.hook.pytest_sessionfinish(session=sess, exitstatus=0)

    if not units and not pinned_w0:
        _safe_emit(
            emit_progress,
            {
                "phase": "collected",
                "total": 0,
                "workers": 1,
                "backend": backend_label,
                "plan_hit": plan_hit,
            },
        )
        terminal_summary_lines_0 = _collect_terminal_summary_lines(
            cfg, root_real, passed=0, failed=0, skipped=0, failures=[]
        )
        cfg._ensure_unconfigure()
        enable_cov_0 = bool(opts.get("enable_cov", False))
        cov_branch_0 = bool(opts.get("cov_branch", False))
        cov_sources_0 = opts.get("cov_sources")
        cov_paths_0 = opts.get("cov_paths")
        cov_lines_0 = _normalize_cov_hits(plan.get("import_cov") or {}, root_real, cov_sources_0, cov_paths_0) if enable_cov_0 else {}
        br_arcs_0 = (
            _normalize_branch_arcs(plan.get("import_branches") or {}, root_real, cov_sources_0, cov_paths_0)
            if (enable_cov_0 and cov_branch_0)
            else {}
        )
        cov_resolved_0 = _collect_cov_resolved_sources(root_real, cov_sources_0, cov_paths_0) if enable_cov_0 else {}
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
            "cov_files_hit": len(cov_lines_0),
            "cov_lines_hit": sum(len(v) for v in cov_lines_0.values()),
            "cov_file_lines": cov_lines_0,
            "branch_arcs": br_arcs_0,
            "cov_resolved_sources": cov_resolved_0,
            "dyn_reach": {},
            "file_durations_ms": {},
            "reruns": 0,
            "flaky": 0,
            "test_cases": [dict(tc) for tc in (plan.get("collect_skipped_cases") or ())] if opts["emit_test_cases"] else [],
            "collect_ms": plan["collect_ms"],
            "exec_ms": 0.0,
            "sym_cases": 0,
            "direct_cases": 0,
            "maxfail_reached": False,
            "cleared_lastfailed": [],
            "report_header_lines": report_header_lines,
            "terminal_summary_lines": terminal_summary_lines_0,
        }

    pinned_nodeids = [all_items[i].nodeid for i in pinned_w0]
    unit_nodeids = [[all_items[i].nodeid for i in upayload] for (_ukind, upayload) in units]
    actual_workers = (
        1
        if plan.get("cap_workers_one", False)
        else max(1, min(opts["workers"], max(1, len(unit_nodeids) + (1 if pinned_nodeids else 0))))
    )
    _safe_emit(
        emit_progress,
        {
            "phase": "collected",
            "total": int(plan.get("total_cases", len(all_items))),
            "workers": actual_workers,
            "backend": backend_label,
            "plan_hit": plan_hit,
        },
    )
    enable_cov = bool(opts["enable_cov"])
    cov_branch = bool(opts.get("cov_branch", False))
    no_fast_asgi = bool(opts.get("no_fast_asgi", False))
    track_dyn_reach = bool(opts["track_dyn_reach"])
    timeout_sec = opts["timeout_sec"]
    max_hits = int(opts["max_hits"])

    q_token = secrets.token_hex(16)
    q_lock = threading.Lock()
    finish_lock = threading.Lock()
    next_unit = [0]
    eff_maxfail = int(plan.get("eff_maxfail", 0) or 0)
    shared_failures = [0]
    maxfail_triggered = [False]
    tmp_dir = tempfile.mkdtemp(prefix=f"ryjin_spawn_{os.getpid()}_")
    _HOST_CTX.active_tmp_dirs.add(tmp_dir)
    active_status_paths = {
        w: os.path.join(tmp_dir, f"active_w{w}.txt") for w in range(actual_workers)
    }
    tc_stream_paths = {
        w: (os.path.join(tmp_dir, f"tc_w{w}.jsonl") if bool(opts["emit_test_cases"]) else None)
        for w in range(actual_workers)
    }
    _HOST_CTX.active_status_paths.update(active_status_paths)
    abort_flag_path = os.path.join(tmp_dir, "abort.flag")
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
                elif op == ord("X"):
                    raw_d = _read_exact_buf(conn, buf, 4)
                    (delta,) = struct.unpack("!I", raw_d)
                    aborted_now = False
                    if eff_maxfail > 0:
                        with q_lock:
                            shared_failures[0] += int(delta)
                            if shared_failures[0] >= eff_maxfail:
                                if not maxfail_triggered[0]:
                                    maxfail_triggered[0] = True
                                    try:
                                        Path(abort_flag_path).write_bytes(b"1")
                                    except OSError:
                                        pass
                                next_unit[0] = len(unit_nodeids)
                                aborted_now = True
                    conn.sendall(b"\x01" if aborted_now else b"\x00")
                elif op == ord("F"):
                    finish_lock.acquire()
                    holds_finish = True
                    conn.sendall(b"K")
                elif op == ord("P"):
                    raw_len = _read_exact_buf(conn, buf, 4)
                    (plen,) = struct.unpack("!I", raw_len)
                    if plen > 65536:
                        return
                    raw_payload = _read_exact_buf(conn, buf, plen)
                    if emit_progress is not None:
                        try:
                            ev = json.loads(raw_payload.decode("utf-8", "replace"))
                            if isinstance(ev, dict):
                                _safe_emit(emit_progress, ev)
                        except Exception:
                            pass
                elif op == ord("U"):
                    if holds_finish:
                        holds_finish = False
                        finish_lock.release()
                    conn.sendall(b"K")
                else:
                    return
        except (OSError, EOFError):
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

    spec_path = os.path.join(tmp_dir, "spawn_spec.json")
    run_uid = uuid.uuid4().hex
    requested_workers = 1 if opts.get("dist") == "no" else max(1, int(opts["workers"]))
    spec = {
        "root": str(root),
        "q_port": q_port,
        "q_token": q_token,
        "abort_flag_path": abort_flag_path,
        "active_status_dir": tmp_dir,
        "run_uid": run_uid,
        "requested_workers": requested_workers,
        "maxfail": opts["maxfail"],
        "lf_active": bool(opts["lf_active"]),
        "ff_active": bool(opts["ff_active"]),
        "lf_nodeids": list(opts["lf_nodeids"]),
        "has_async_tests": bool(opts["has_async_tests"]),
        "uses_hypothesis": opts["uses_hypothesis"],
        "capture_durations": bool(opts["capture_durations"]),
        "durations_n": opts["durations_n"],
        "durations_min": float(opts["durations_min"]),
        "prev_lastfailed": list(opts["prev_lastfailed"]),
        "expected_nodeids": [it.nodeid for it in all_items],
        "pinned_nodeids": pinned_nodeids,
        "unit_nodeids": unit_nodeids,
        "targets": opts["targets"],
        "keyword": opts["keyword"],
        "markexpr": opts["markexpr"],
        "zero_assert": opts["zero_assert"],
        "locked_files": opts["locked_files"],
        "ignores": opts["ignores"],
        "ignore_globs": opts["ignore_globs"],
        "deselect": opts["deselect"],
        "basetemp": opts["basetemp"],
        "config_file": opts["config_file"],
        "rootdir": opts["rootdir"],
        "disable_warnings": bool(opts["disable_warnings"]),
        "import_mode": opts["import_mode"],
        "dist": opts["dist"],
        "plugins": opts["plugins"],
        "disable_plugin_autoload": bool(opts["disable_plugin_autoload"]),
        "override_ini": opts["override_ini"],
        "warnings_f": opts["warnings_f"],
        "shard": list(opts["shard"]) if opts["shard"] is not None else None,
        "resolved_seed": opts["resolved_seed"],
        "enable_cov": enable_cov,
        "cov_branch": cov_branch,
        "no_fast_asgi": no_fast_asgi,
        "subproc_zygote_cfg": opts.get("subproc_zygote_cfg"),
        "replay_record": bool(opts.get("replay_record", False)),
        "async_io_concurrency": int(opts.get("async_io_concurrency", 1)),
        "hermetic_async_files": list(opts.get("hermetic_async_files") or ()),
        "cov_context": opts.get("cov_context"),
        "no_src_path": bool(opts.get("no_src_path", False)),
        "prewarm_cexts": list(opts.get("prewarm_cexts") or ()),
        "extra_cli_args": list(opts.get("extra_cli_args") or ()),
        "cov_sources": list(opts.get("cov_sources") or ()),
        "cov_paths": [list(g) for g in (opts.get("cov_paths") or ())],
        "stream_progress": emit_progress is not None,
        "track_dyn_reach": track_dyn_reach,
        "llm": opts["llm"],
        "llm_full_tb": opts["llm_full_tb"],
        "expect_red": opts["expect_red"],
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
        "emit_test_cases": opts["emit_test_cases"],
        "reruns": opts["reruns"],
        "reruns_delay": opts["reruns_delay"],
        "only_rerun": opts["only_rerun"],
        "snapshot_warn_unused": opts["snapshot_warn_unused"],
        "snapshot_details": opts["snapshot_details"],
        "env_baseline": dict(_ENV_OVERLAY_MGR.baseline),
        "env_last_overlay": dict(_ENV_OVERLAY_MGR.last_overlay),
        "serialize_sessionfinish": bool(plan.get("has_custom_sessionfinish", False)),
    }
    Path(spec_path).write_text(json.dumps(spec), encoding="utf-8")

    spool_env = _SubprocessSpoolEnv(
        root_real,
        enable_cov=enable_cov,
        active=(enable_cov or track_dyn_reach),
        cov_branch=cov_branch,
        cov_paths=opts.get("cov_paths"),
        cov_sources=opts.get("cov_sources"),
    )
    procs: list[subprocess.Popen[bytes]] = []
    w_files: list[str] = []
    err_files: list[str] = []
    merged_cov: dict[str, set[int]] = (
        {k: set(v) for k, v in (plan.get("import_cov") or {}).items()} if enable_cov else {}
    )
    merged_branches: dict[str, set[tuple[int, int]]] = (
        {k: set(v) for k, v in (plan.get("import_branches") or {}).items()}
        if (enable_cov and cov_branch)
        else {}
    )
    merged_dyn_reach: dict[str, set[str]] = {}
    merged_durations: dict[str, float] = {}
    max_worker_exec_ms = 0.0
    all_probes: list[dict[str, Any]] = []
    all_snapshot_updates: list[dict[str, Any]] = []
    all_test_cases: list[dict[str, Any]] = []
    all_phase_durs: list[list[Any]] = []
    all_replay_capsules: list[dict[str, Any]] = []
    tot_hidden_durs = 0
    all_failures: list[dict[str, Any]] = []
    worker_errors: list[str] = []
    tot_pass = 0
    tot_skip = 0
    tot_reruns = 0
    tot_flaky = 0
    any_maxfail = False
    merged_cleared_lf: set[str] = set()
    timed_out_resp: dict[str, Any] | None = None
    host_script = str(Path(__file__).resolve())

    subproc_zygote_mgr = opts.get("subproc_zygote_mgr")
    try:
        if subproc_zygote_mgr is not None:
            subproc_zygote_mgr.start_control_loop()
        with spool_env:
            for w in range(actual_workers):
                wf = os.path.join(tmp_dir, f"w{w}.pkl")
                ef = os.path.join(tmp_dir, f"w{w}.stderr")
                w_files.append(wf)
                err_files.append(ef)
                # Redirect stderr to a file instead of a pipe so verbose workers never block
                # on OS pipe capacity while the coordinator waits for all subprocesses to exit.
                with open(ef, "wb") as err_fh:
                    proc = subprocess.Popen(
                        [sys.executable, host_script, "--spawn-worker", spec_path, str(w), wf],
                        cwd=str(root),
                        stdin=subprocess.DEVNULL,
                        stdout=subprocess.DEVNULL,
                        stderr=err_fh,
                    )
                    procs.append(proc)
                    _HOST_CTX.active_worker_procs[w] = proc

            deadline = (time.monotonic() + max(0.0, timeout_sec)) if timeout_sec is not None else None
            if deadline is None and _HOST_CTX.lifeline_fd < 0:
                for w, p in enumerate(procs):
                    p.wait()
                    _HOST_CTX.active_worker_procs.pop(w, None)
            else:
                step = 0.0005
                while True:
                    unfinished_now = [w for w, p in enumerate(procs) if p.poll() is None]
                    for w in range(actual_workers):
                        if w not in unfinished_now:
                            _HOST_CTX.active_worker_procs.pop(w, None)
                    if not unfinished_now:
                        break
                    if _check_lifeline_eof():
                        _terminate_and_cleanup_host(signal.SIGTERM, "parent terminated")
                    if deadline is not None and time.monotonic() >= deadline:
                        unfinished_set = set(unfinished_now)
                        now_to = time.time()
                        unfinished_info: list[tuple[int, str | None, float | None]] = []
                        for w in unfinished_now:
                            nid, el = _read_active_worker_status(active_status_paths[w], now_to)
                            unfinished_info.append((w, nid, el))
                        for w in unfinished_now:
                            try:
                                procs[w].kill()
                            except OSError:
                                pass
                        for w in unfinished_now:
                            try:
                                procs[w].wait(timeout=2.0)
                            except Exception:
                                pass
                            _HOST_CTX.active_worker_procs.pop(w, None)
                        p_pass = 0
                        p_skip = 0
                        p_reruns = 0
                        p_flaky = 0
                        p_fails: list[dict[str, Any]] = []
                        p_tcs: list[dict[str, Any]] = []
                        for w in range(actual_workers):
                            if w in unfinished_set or procs[w].returncode != 0:
                                continue
                            pw = Path(w_files[w])
                            if not pw.is_file():
                                continue
                            try:
                                part = pickle.loads(pw.read_bytes())
                                p_pass += int(part["passed"])
                                p_skip += int(part["skipped"])
                                p_reruns += int(part.get("reruns", 0))
                                p_flaky += int(part.get("flaky", 0))
                                p_fails.extend(part.get("failures") or ())
                                p_tcs.extend(part.get("test_cases") or ())
                            except Exception:
                                pass
                        if bool(opts["emit_test_cases"]):
                            for w in unfinished_now:
                                up, us, uf, utcs = _read_partial_worker_test_cases(tc_stream_paths[w])
                                p_pass += up
                                p_skip += us
                                p_fails.extend(uf)
                                p_tcs.extend(utcs)
                        timed_out_resp = _make_timeout_response(
                            backend_label=backend_label,
                            actual_workers=actual_workers,
                            timeout_sec=float(timeout_sec or 0.0),
                            collect_ms=plan["collect_ms"],
                            t_exec0=t_exec0,
                            sym_cases=plan["sym_cases"],
                            direct_cases=plan["direct_cases"],
                            unfinished_workers=unfinished_info,
                            root_real=root_real,
                            emit_test_cases=bool(opts["emit_test_cases"]),
                            partial_passed=p_pass,
                            partial_skipped=p_skip,
                            partial_failures=p_fails,
                            partial_test_cases=p_tcs,
                            partial_reruns=p_reruns,
                            partial_flaky=p_flaky,
                        )
                        break
                    _wait_poll_slice(step)
                    if step < 0.01:
                        step = min(0.01, step * 2.0)

            if timed_out_resp is None:
                session_exit_code: int | None = None
                session_exit_reason: str | None = None
                crashed_spawn_nids: list[str] = []
                crashed_spawn_prefetched: list[int] = []
                for w, (proc, wf, ef) in enumerate(zip(procs, w_files, err_files)):
                    err_txt = ""
                    try:
                        err_txt = _scrub_secrets_in_text(
                            Path(ef).read_bytes()[-8192:].decode("utf-8", "replace").strip()
                        )
                    except OSError:
                        pass
                    if proc.returncode != 0 or not Path(wf).is_file():
                        crashed_nid, crashed_elapsed = _read_active_worker_status(
                            active_status_paths[w], time.time()
                        )
                        if crashed_nid is not None:
                            up, us, uf, utcs = _read_partial_worker_test_cases(tc_stream_paths[w])
                            tot_pass += up
                            tot_skip += us
                            all_failures.extend(uf)
                            all_test_cases.extend(utcs)
                            detail = f": {err_txt}" if err_txt else ""
                            sig_s = -proc.returncode if (proc.returncode is not None and proc.returncode < 0) else None
                            code_s = proc.returncode if (proc.returncode is not None and proc.returncode >= 0) else None
                            fe_c, tc_c = _make_worker_crash_failure_and_tc(
                                w,
                                proc.pid,
                                code_s,
                                sig_s,
                                crashed_nid,
                                crashed_elapsed,
                                detail,
                                root_real,
                                bool(opts["emit_test_cases"]),
                            )
                            all_failures.append(fe_c)
                            if tc_c is not None and not any(tc.get("node_id") == crashed_nid for tc in utcs):
                                all_test_cases.append(tc_c)
                            crashed_spawn_nids.append(crashed_nid)
                            try:
                                _sp_nup = Path(f"{active_status_paths[w]}.next_u")
                                if _sp_nup.is_file():
                                    _sp_pidx = int(_sp_nup.read_text(encoding="ascii").strip())
                                    if 0 <= _sp_pidx < len(unit_nodeids):
                                        crashed_spawn_prefetched.append(_sp_pidx)
                            except (OSError, ValueError):
                                pass
                            continue
                        if proc.returncode != 0:
                            detail = f": {err_txt}" if err_txt else ""
                            worker_errors.append(
                                f"spawn worker {w} (pid={proc.pid}) exited abnormally (code={proc.returncode}){detail}"
                            )
                        else:
                            worker_errors.append(
                                f"spawn worker {w} (pid={proc.pid}) exited without writing result file"
                            )
                        continue
                    p_w = Path(wf)
                    try:
                        part = pickle.loads(p_w.read_bytes())
                    except Exception as exc:
                        worker_errors.append(
                            _scrub_secrets_in_text(
                                f"spawn worker {w} (pid={proc.pid}) wrote invalid result: {exc}"
                            )
                        )
                        continue
                    tot_pass += int(part["passed"])
                    tot_skip += int(part["skipped"])
                    tot_reruns += int(part.get("reruns", 0))
                    tot_flaky += int(part.get("flaky", 0))
                    any_maxfail = any_maxfail or bool(part.get("maxfail_reached", False))
                    if session_exit_code is None and part.get("session_exit_code") is not None:
                        session_exit_code = int(part["session_exit_code"])
                        session_exit_reason = part.get("session_exit_reason")
                    merged_cleared_lf.update(part.get("cleared_lastfailed") or ())
                    all_failures.extend(part["failures"])
                    for fn, lines in part["cov"].items():
                        merged_cov.setdefault(fn, set()).update(lines)
                    for fn, arcs in (part.get("branch_arcs") or {}).items():
                        merged_branches.setdefault(fn, set()).update(arcs)
                    for mod_rel, tset in (part.get("dyn_reach") or {}).items():
                        merged_dyn_reach.setdefault(mod_rel, set()).update(tset)
                    fdurs = part.get("file_durations_ms") or {}
                    w_exec_ms = sum(
                        float(ms)
                        for k, ms in fdurs.items()
                        if not str(k).startswith(("fn::", "node::", "xgroup::"))
                    )
                    if w_exec_ms > max_worker_exec_ms:
                        max_worker_exec_ms = w_exec_ms
                    for frel, ms in fdurs.items():
                        merged_durations[frel] = merged_durations.get(frel, 0.0) + float(ms)
                    all_probes.extend(part.get("probes") or ())
                    all_snapshot_updates.extend(part.get("snapshot_updates") or ())
                    all_test_cases.extend(part.get("test_cases") or ())
                    all_phase_durs.extend(part.get("phase_durations") or ())
                    all_replay_capsules.extend(part.get("replay_capsules") or ())
                    tot_hidden_durs += int(part.get("hidden_durations", 0))

                if crashed_spawn_nids and not worker_errors:
                    max_sp_respawns = min(8, max(1, len(unit_nodeids) + (1 if pinned_nodeids else 0)))
                    sp_respawn_i = 0
                    pending_sp_nids = list(crashed_spawn_nids)
                    pending_sp_prefetched = list(crashed_spawn_prefetched)
                    while (pending_sp_nids or pending_sp_prefetched) and sp_respawn_i < max_sp_respawns:
                        tail_nodeid_units: list[list[str]] = []
                        for _pidx in pending_sp_prefetched:
                            if 0 <= _pidx < len(unit_nodeids):
                                tail_nodeid_units.append(list(unit_nodeids[_pidx]))
                        pending_sp_prefetched = []
                        for cnid in pending_sp_nids:
                            if cnid in pinned_nodeids:
                                ppos = pinned_nodeids.index(cnid)
                                if ppos + 1 < len(pinned_nodeids):
                                    tail_nodeid_units.append(list(pinned_nodeids[ppos + 1 :]))
                                continue
                            for ulist in unit_nodeids:
                                if cnid in ulist:
                                    upos = ulist.index(cnid)
                                    if upos + 1 < len(ulist):
                                        tail_nodeid_units.append(list(ulist[upos + 1 :]))
                                    break
                        pending_sp_nids = []
                        with q_lock:
                            rem_units = list(tail_nodeid_units) + list(unit_nodeids[next_unit[0] :])
                            if not rem_units:
                                break
                            unit_nodeids[:] = rem_units
                            next_unit[0] = 0
                        rep_w = actual_workers + sp_respawn_i
                        sp_respawn_i += 1
                        rep_spec = dict(spec)
                        rep_spec["pinned_nodeids"] = []
                        rep_spec["unit_nodeids"] = list(unit_nodeids)
                        rep_spec_path = os.path.join(tmp_dir, f"spec_r{rep_w}.json")
                        Path(rep_spec_path).write_text(json.dumps(rep_spec), encoding="utf-8")
                        rep_wf = os.path.join(tmp_dir, f"w{rep_w}.pkl")
                        rep_ef = os.path.join(tmp_dir, f"w{rep_w}.stderr")
                        rep_status_p = os.path.join(tmp_dir, f"active_w{rep_w}.txt")
                        rep_tc_p = os.path.join(tmp_dir, f"tc_w{rep_w}.jsonl") if bool(opts["emit_test_cases"]) else None
                        with open(rep_ef, "wb") as rep_err_fh:
                            rep_proc = subprocess.Popen(
                                [sys.executable, host_script, "--spawn-worker", rep_spec_path, str(rep_w), rep_wf],
                                cwd=str(root),
                                stdin=subprocess.DEVNULL,
                                stdout=subprocess.DEVNULL,
                                stderr=rep_err_fh,
                            )
                            rep_proc.wait()
                        rep_err_txt = ""
                        try:
                            rep_err_txt = _scrub_secrets_in_text(
                                Path(rep_ef).read_bytes()[-8192:].decode("utf-8", "replace").strip()
                            )
                        except OSError:
                            pass
                        if rep_proc.returncode != 0 or not Path(rep_wf).is_file():
                            rc_nid, rc_el = _read_active_worker_status(rep_status_p, time.time())
                            if rc_nid is not None:
                                up, us, uf, utcs = _read_partial_worker_test_cases(rep_tc_p)
                                tot_pass += up
                                tot_skip += us
                                all_failures.extend(uf)
                                all_test_cases.extend(utcs)
                                sig_r = -rep_proc.returncode if (rep_proc.returncode is not None and rep_proc.returncode < 0) else None
                                code_r = rep_proc.returncode if (rep_proc.returncode is not None and rep_proc.returncode >= 0) else None
                                fe_r, tc_r = _make_worker_crash_failure_and_tc(
                                    rep_w,
                                    rep_proc.pid,
                                    code_r,
                                    sig_r,
                                    rc_nid,
                                    rc_el,
                                    (f": {rep_err_txt}" if rep_err_txt else ""),
                                    root_real,
                                    bool(opts["emit_test_cases"]),
                                )
                                all_failures.append(fe_r)
                                if tc_r is not None and not any(tc.get("node_id") == rc_nid for tc in utcs):
                                    all_test_cases.append(tc_r)
                                pending_sp_nids.append(rc_nid)
                                try:
                                    _rp_nup = Path(f"{rep_status_p}.next_u")
                                    if _rp_nup.is_file():
                                        _rp_pidx = int(_rp_nup.read_text(encoding="ascii").strip())
                                        if 0 <= _rp_pidx < len(unit_nodeids):
                                            pending_sp_prefetched.append(_rp_pidx)
                                except (OSError, ValueError):
                                    pass
                                continue
                            detail_r = f": {rep_err_txt}" if rep_err_txt else ""
                            worker_errors.append(
                                f"spawn worker {rep_w} (pid={rep_proc.pid}) exited abnormally (code={rep_proc.returncode}){detail_r}"
                            )
                            break
                        part_r = pickle.loads(Path(rep_wf).read_bytes())
                        tot_pass += int(part_r["passed"])
                        tot_skip += int(part_r["skipped"])
                        tot_reruns += int(part_r.get("reruns", 0))
                        tot_flaky += int(part_r.get("flaky", 0))
                        any_maxfail = any_maxfail or bool(part_r.get("maxfail_reached", False))
                        merged_cleared_lf.update(part_r.get("cleared_lastfailed") or ())
                        all_failures.extend(part_r["failures"])
                        for fn, lines in part_r["cov"].items():
                            merged_cov.setdefault(fn, set()).update(lines)
                        for fn, arcs in (part_r.get("branch_arcs") or {}).items():
                            merged_branches.setdefault(fn, set()).update(arcs)
                        for mod_rel, tset in (part_r.get("dyn_reach") or {}).items():
                            merged_dyn_reach.setdefault(mod_rel, set()).update(tset)
                        for frel, ms in (part_r.get("file_durations_ms") or {}).items():
                            merged_durations[frel] = merged_durations.get(frel, 0.0) + float(ms)
                        all_probes.extend(part_r.get("probes") or ())
                        all_snapshot_updates.extend(part_r.get("snapshot_updates") or ())
                        all_test_cases.extend(part_r.get("test_cases") or ())
                        all_phase_durs.extend(part_r.get("phase_durations") or ())
                        all_replay_capsules.extend(part_r.get("replay_capsules") or ())
                        tot_hidden_durs += int(part_r.get("hidden_durations", 0))

                spool_env.merge_into(merged_cov, merged_dyn_reach, merged_branches if cov_branch else None)
    finally:
        _HOST_CTX.active_worker_procs.clear()
        for w in active_status_paths:
            _HOST_CTX.active_status_paths.pop(w, None)
        _HOST_CTX.active_tmp_dirs.discard(tmp_dir)
        if subproc_zygote_mgr is not None:
            subproc_zygote_mgr.stop_control_loop()
        stop_srv.set()
        try:
            srv.close()
        except OSError:
            pass
        acc_thread.join(timeout=1.0)
        shutil.rmtree(tmp_dir, ignore_errors=True)

    if timed_out_resp is not None:
        cfg._ensure_unconfigure()
        return timed_out_resp
    if worker_errors:
        cfg._ensure_unconfigure()
        return {
            "ok": False,
            "error": "; ".join(worker_errors),
            "backend_used": backend_label,
            "workers_used": actual_workers,
        }

    cov_file_lines = _normalize_cov_hits(merged_cov, root_real, opts.get("cov_sources"), opts.get("cov_paths")) if enable_cov else {}
    branch_arcs_out = (
        _normalize_branch_arcs(merged_branches, root_real, opts.get("cov_sources"), opts.get("cov_paths"))
        if (enable_cov and cov_branch)
        else {}
    )
    cov_resolved_out = (
        _collect_cov_resolved_sources(root_real, opts.get("cov_sources"), opts.get("cov_paths"))
        if enable_cov
        else {}
    )
    dyn_reach_out = _normalize_dyn_reach(merged_dyn_reach)
    probes_out = _finalize_probes(all_probes, max_hits)
    durations_out = {k: round(v, 2) for k, v in sorted(merged_durations.items())}
    if os.environ.get("RYJIN_BENCH_METRICS") == "1":
        try:
            bm_dir = Path(root_real) / ".ryjin_cache"
            bm_dir.mkdir(parents=True, exist_ok=True)
            (bm_dir / "bench_metrics.json").write_text(
                json.dumps({"max_worker_exec_ms": round(max_worker_exec_ms, 2)}),
                encoding="utf-8",
            )
        except OSError:
            pass
    exec_ms = round((time.perf_counter() - t_exec0) * 1000.0, 2)
    maxfail_reached = (
        any_maxfail
        or maxfail_triggered[0]
        or (eff_maxfail > 0 and len(all_failures) >= eff_maxfail)
    )
    terminal_summary_lines = _collect_terminal_summary_lines(
        cfg,
        root_real,
        passed=tot_pass,
        failed=len(all_failures),
        skipped=tot_skip,
        failures=all_failures,
    )
    cfg._ensure_unconfigure()
    res_sp = {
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
        "branch_arcs": branch_arcs_out,
        "cov_resolved_sources": cov_resolved_out,
        "dyn_reach": dyn_reach_out,
        "file_durations_ms": durations_out,
        "reruns": tot_reruns,
        "flaky": tot_flaky,
        "test_cases": all_test_cases,
        "collect_ms": plan["collect_ms"],
        "exec_ms": exec_ms,
        "sym_cases": plan["sym_cases"],
        "direct_cases": plan["direct_cases"],
        "maxfail_reached": bool(maxfail_reached),
        "cleared_lastfailed": sorted(merged_cleared_lf),
        "collected_test_files": list(plan.get("collected_test_files") or ()),
        "phase_durations": all_phase_durs,
        "hidden_durations": tot_hidden_durs,
        "replay_capsules": all_replay_capsules,
        "replay_collection_symbols": list(plan.get("collection_symbols") or ()),
        "report_header_lines": report_header_lines,
        "terminal_summary_lines": terminal_summary_lines,
    }
    if session_exit_code is not None:
        res_sp["session_exit_code"] = session_exit_code
        if session_exit_reason:
            res_sp["session_exit_reason"] = session_exit_reason
    return res_sp


def run_spawn_worker_cli(spec_path: str, wid_str: str, out_pkl_path: str) -> None:
    wid = int(wid_str)
    spec = json.loads(Path(spec_path).read_text(encoding="utf-8"))
    root = Path(spec["root"]).resolve()
    if "env_baseline" in spec:
        _ENV_OVERLAY_MGR.seed_baseline(spec["env_baseline"], spec.get("env_last_overlay"))
    _, _env_overlay = _ENV_OVERLAY_MGR.apply_for_root(
        root, list(spec["override_ini"]), config_file=spec.get("config_file")
    )
    _env_no_auto = bool(_env_overlay.get("PYTEST_DISABLE_PLUGIN_AUTOLOAD"))
    disable_plugin_autoload = bool(spec.get("disable_plugin_autoload", False)) or _env_no_auto
    snap_mod = None
    if spec.get("snapshot_update"):
        _configure_sys_path(
            root,
            import_mode=_resolve_effective_import_mode(
                root,
                spec.get("import_mode"),
                override_ini=list(spec["override_ini"]),
                config_file=spec.get("config_file"),
            ),
        )
        import ryjin.snapshot  # noqa: F401
        _rsnap = sys.modules["ryjin.snapshot"]
        _rsnap._reset_update_mode(True)
        snap_mod = _rsnap

    requested_workers = max(1, int(spec.get("requested_workers", 1)))
    _apply_worker_thread_caps(requested_workers)
    wid_label = "master" if requested_workers <= 1 else f"gw{wid}"
    run_uid = str(spec.get("run_uid") or uuid.uuid4().hex)
    raw_bt = spec.get("basetemp")
    if raw_bt:
        _validate_basetemp_dir(root, raw_bt)
    worker_bt = os.path.join(raw_bt, f"gw{wid}") if raw_bt else None
    plan = _build_session_and_plan(
        root=root,
        targets=list(spec["targets"]),
        keyword=spec["keyword"],
        markexpr=spec["markexpr"],
        zero_assert_files=list(spec["zero_assert"]),
        n_workers=requested_workers,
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
        emit_test_cases=bool(spec.get("emit_test_cases", False)),
        reruns=int(spec.get("reruns", 0)),
        reruns_delay=float(spec.get("reruns_delay", 0.0)),
        only_rerun=list(spec.get("only_rerun") or ()),
        snapshot_warn_unused=bool(spec.get("snapshot_warn_unused", False)),
        snapshot_details=bool(spec.get("snapshot_details", False)),
        maxfail=spec.get("maxfail"),
        lf_active=bool(spec.get("lf_active", False)),
        ff_active=bool(spec.get("ff_active", False)),
        lf_nodeids=list(spec.get("lf_nodeids") or ()),
        has_async_tests=bool(spec.get("has_async_tests", False)),
        capture_durations=bool(spec.get("capture_durations", False)),
        ignore_globs=list(spec.get("ignore_globs") or ()),
        deselect=list(spec.get("deselect") or ()),
        basetemp=worker_bt,
        config_file=spec.get("config_file"),
        rootdir=spec.get("rootdir"),
        disable_warnings=bool(spec.get("disable_warnings", False)),
        run_custom_runtestloop=False,
        import_mode=spec.get("import_mode"),
        dist=spec.get("dist"),
        plugins=list(spec.get("plugins") or ()),
        disable_plugin_autoload=disable_plugin_autoload,
        xdist_worker_id=wid_label,
        xdist_testrun_uid=run_uid,
        uses_hypothesis=spec.get("uses_hypothesis"),
        enable_cov=bool(spec["enable_cov"]),
        cov_branch=bool(spec.get("cov_branch", False)),
        cov_sources=list(spec.get("cov_sources") or ()),
        cov_paths=list(spec.get("cov_paths") or ()),
        no_fast_asgi=bool(spec.get("no_fast_asgi", False)),
        extra_cli_args=list(spec.get("extra_cli_args") or ()),
        replay_record=bool(spec.get("replay_record", False)),
        async_io_concurrency=int(spec.get("async_io_concurrency", 1)),
        hermetic_async_files=list(spec.get("hermetic_async_files") or ()),
        cov_context=spec.get("cov_context"),
        no_src_path=bool(spec.get("no_src_path", False)),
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
    abort_flag_path = str(spec.get("abort_flag_path") or "")
    aborted_local = [False]
    eff_maxfail = int(plan.get("eff_maxfail", 0) or 0)

    def _spawn_check_abort() -> bool:
        if aborted_local[0]:
            return True
        if abort_flag_path and os.path.exists(abort_flag_path):
            aborted_local[0] = True
            return True
        return False

    def _spawn_report_fail(delta: int) -> bool:
        if aborted_local[0]:
            return True
        try:
            conn.sendall(b"X" + struct.pack("!I", int(delta)))
            if _recv_exact(1) == b"\x01":
                aborted_local[0] = True
                return True
        except (OSError, EOFError):
            aborted_local[0] = True
            return True
        return False

    emit_spawn_prog = None
    if spec.get("stream_progress"):
        def _emit_spawn_prog(ev: dict[str, Any]) -> None:
            raw = json.dumps(ev, ensure_ascii=False).encode("utf-8")
            if len(raw) <= 65536:
                conn.sendall(b"P" + struct.pack("!I", len(raw)) + raw)

        emit_spawn_prog = _emit_spawn_prog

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
            emit_test_cases=bool(spec.get("emit_test_cases", False)),
            cov_sources=list(spec.get("cov_sources") or ()),
            cov_paths=list(spec.get("cov_paths") or ()),
            emit_progress=emit_spawn_prog,
            maxfail_limit=eff_maxfail,
            shared_check_abort=_spawn_check_abort if eff_maxfail > 0 else None,
            shared_report_fail=_spawn_report_fail if eff_maxfail > 0 else None,
            prev_lastfailed=list(spec.get("prev_lastfailed") or ()),
            expect_red=bool(spec.get("expect_red", False)),
            capture_durations=bool(spec.get("capture_durations", False)),
            durations_n=spec.get("durations_n"),
            durations_min=float(spec.get("durations_min", 0.005)),
            worker_id_label=wid_label,
            testrun_uid=run_uid,
            set_xdist_env=True,
            requested_workers=requested_workers,
            cov_branch=bool(spec.get("cov_branch", False)),
            no_fast_asgi=bool(spec.get("no_fast_asgi", False)),
            subproc_zygote_cfg=spec.get("subproc_zygote_cfg"),
            replay_record=bool(spec.get("replay_record", False)),
            async_io_concurrency=int(spec.get("async_io_concurrency", 1)),
            hermetic_async_files=list(spec.get("hermetic_async_files") or ()),
            cov_context=spec.get("cov_context"),
            active_status_path=(
                os.path.join(str(spec["active_status_dir"]), f"active_w{wid}.txt")
                if spec.get("active_status_dir")
                else None
            ),
            tc_stream_path=(
                os.path.join(str(spec["active_status_dir"]), f"tc_w{wid}.jsonl")
                if (spec.get("active_status_dir") and bool(spec.get("emit_test_cases", False)))
                else None
            ),
        )
        if spec.get("enable_cov"):
            for fn, lines in (plan.get("import_cov") or {}).items():
                part["cov"].setdefault(fn, set()).update(lines)
            if spec.get("cov_branch"):
                for fn, arcs in (plan.get("import_branches") or {}).items():
                    part.setdefault("branch_arcs", {}).setdefault(fn, set()).update(arcs)
        if serialize_finish:
            conn.sendall(b"F")
            _recv_exact(1)
        try:
            _sp_exit = (
                part["session_exit_code"]
                if part.get("session_exit_code") is not None
                else (1 if part["failures"] else 0)
            )
            plan["cfg"].hook.pytest_sessionfinish(
                session=plan["sess"], exitstatus=_sp_exit
            )
        except (KeyboardInterrupt, SystemExit):
            raise
        except BaseException as _sf_exc:
            from _pytest.outcomes import Exit as _PytestExit
            if isinstance(_sf_exc, _PytestExit):
                part["session_exit_code"] = _pytest_exit_code(_sf_exc)
                part["session_exit_reason"] = _scrub_secrets_in_text(
                    str(getattr(_sf_exc, "msg", None) or _sf_exc or ""),
                    _collect_exc_secret_values(_sf_exc, os.path.realpath(str(root))),
                )
            else:
                part["failures"].append(_make_sessionfinish_failure(_sf_exc))
        finally:
            try:
                _safe_unconfigure(plan["cfg"])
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


_PREWARM_CEXT_NEVER = frozenset({
    "time_machine",
    "_time_machine",
    "pytest_cov",
    "coverage",
    "torch",
})
_DEFAULT_SAFE_THIRD_PARTY_PREWARM: tuple[str, ...] = (
    "pydantic",
    "jinja2",
    "yaml",
    "jsonschema",
    "black",
    "isort",
    "msgspec",
    "graphql",
)


def _prewarm_fork_cexts(
    root: Path,
    prewarm_cexts: list[str] | tuple[str, ...],
) -> list[str]:
    """Pre-import safe third-party C-extension modules once before fork so workers share pages."""
    if (
        not prewarm_cexts
        or not hasattr(os, "fork")
        or _process_threads_count() != 1
        or _torch_cuda_initialized()
    ):
        return []
    cache_dir = root / ".ryjin_cache"
    cache_path = cache_dir / "threaded_cexts_v1.json"
    blocked_threaded: set[str] = set()
    try:
        if cache_path.is_file():
            raw = json.loads(cache_path.read_text(encoding="utf-8"))
            if isinstance(raw, list):
                blocked_threaded = {str(x) for x in raw if isinstance(x, str) and x}
    except Exception:
        blocked_threaded = set()

    root_real = os.path.normcase(os.path.realpath(str(root)))
    root_prefix = root_real if root_real.endswith(os.sep) else root_real + os.sep
    venv_parts = _EXCLUDED_PATH_PARTS | {"dist-packages"}

    def _is_first_party_spec_path(p_val: Any) -> bool:
        if not isinstance(p_val, (str, os.PathLike)):
            return False
        try:
            raw_p = os.fspath(p_val)
        except TypeError:
            return False
        if not isinstance(raw_p, str) or not raw_p or raw_p in ("built-in", "frozen"):
            return False
        real_p = os.path.normcase(os.path.realpath(raw_p))
        if not (real_p == root_real or real_p.startswith(root_prefix)):
            return False
        rel_p = real_p[len(root_prefix) :].replace("\\", "/") if real_p.startswith(root_prefix) else ""
        if rel_p:
            parts = rel_p.split("/")
            if any(pt in venv_parts or pt.startswith(".venv") for pt in parts):
                return False
        return True

    loaded: list[str] = []
    for raw_mod in prewarm_cexts:
        mod_name = raw_mod.strip() if isinstance(raw_mod, str) else ""
        if (
            not mod_name
            or mod_name in sys.modules
            or mod_name in blocked_threaded
            or mod_name in _PREWARM_CEXT_NEVER
        ):
            continue
        try:
            spec = importlib.util.find_spec(mod_name)
        except Exception:
            continue
        if spec is None:
            continue
        if _is_first_party_spec_path(spec.origin):
            continue
        if spec.submodule_search_locations and any(
            _is_first_party_spec_path(loc) for loc in spec.submodule_search_locations
        ):
            continue
        t_before = _process_threads_count()
        try:
            __import__(mod_name)
        except Exception:
            continue
        loaded.append(mod_name)
        t_after = _process_threads_count()
        if t_after > t_before or _torch_cuda_initialized():
            if t_after > t_before:
                blocked_threaded.add(mod_name)
                try:
                    os.makedirs(cache_dir, exist_ok=True)
                    tmp_p = cache_dir / f"threaded_cexts_v1.{os.getpid()}.{time.time_ns()}.tmp"
                    tmp_p.write_text(
                        json.dumps(sorted(blocked_threaded), ensure_ascii=False),
                        encoding="utf-8",
                    )
                    os.replace(tmp_p, cache_path)
                except OSError:
                    pass
            break
    return loaded


def _make_worker_crash_failure_and_tc(
    w: int,
    pid: int,
    code: int | None,
    sig: int | None,
    crashed_nid: str,
    crashed_elapsed: float | None,
    err_detail: str,
    root_real: str,
    emit_test_cases: bool,
) -> tuple[dict[str, Any], dict[str, Any] | None]:
    raw_desc = (
        f"worker {w} (pid={pid}) crashed with signal {sig}"
        if sig is not None
        else f"worker {w} (pid={pid}) exited unexpectedly with code {code}"
    )
    if err_detail:
        raw_desc = f"{raw_desc}{err_detail}"
    scrubbed_desc = _scrub_secrets_in_text(raw_desc)
    dur_ms = round(float(crashed_elapsed or 0.0) * 1000.0, 2)
    fail_entry: dict[str, Any] = {
        "node_id": crashed_nid,
        "duration_ms": dur_ms,
        "stage": "call",
        "exc_type": "WorkerCrash",
        "hit_project_code": False,
        "longrepr": scrubbed_desc,
    }
    tc_entry: dict[str, Any] | None = None
    if emit_test_cases:
        file_part = crashed_nid.split("::", 1)[0]
        c_cls, c_name = _split_collect_nodeid_for_junit(crashed_nid, file_part, root_real)
        tc_entry = {
            "node_id": crashed_nid,
            "file": file_part,
            "classname": c_cls,
            "name": c_name,
            "status": "error",
            "duration_ms": dur_ms,
            "retries": 0,
            "flaky": False,
            "message": f"WorkerCrash: {scrubbed_desc[:200]}",
            "trace": scrubbed_desc,
            "stdout": None,
            "stderr": None,
            "rerun_traces": [],
        }
    return fail_entry, tc_entry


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
    emit_test_cases: bool = False,
    cov_sources: list[str] | None = None,
    cov_paths: list[list[str]] | tuple[tuple[str, ...], ...] | None = None,
    emit_progress: Any = None,
    plan_hit: bool = False,
    prev_lastfailed: list[str] | None = None,
    expect_red: bool = False,
    capture_durations: bool = False,
    durations_n: int | None = None,
    durations_min: float = 0.005,
    cov_branch: bool = False,
    no_fast_asgi: bool = False,
    subproc_zygote_cfg: dict[str, Any] | None = None,
    replay_record: bool = False,
    subproc_zygote_mgr: Any = None,
    async_io_concurrency: int = 1,
    hermetic_async_files: list[str] | None = None,
    cov_context: str | None = None,
    prewarm_cexts: list[str] | None = None,
) -> dict[str, Any]:
    _raise_nofile_soft_limit()
    t_exec0 = time.perf_counter()
    root_real = os.path.realpath(str(root))
    global _COLLECTED_TEST_RELS
    _COLLECTED_TEST_RELS = set(plan.get("collected_test_files") or ())
    if plan["collection_failed"]:
        cfg = plan["cfg"]
        sess = plan["sess"]
        tr = cfg.pluginmanager.get_plugin("terminalreporter")
        if tr is not None:
            cfg.pluginmanager.unregister(tr)
        cfg.hook.pytest_sessionfinish(session=sess, exitstatus=1)
        cfg._ensure_unconfigure()
        return _build_collection_error_response(
            backend_label=backend_label,
            raw_failures=list(plan.get("collect_failures") or ()),
            collect_ms=float(plan["collect_ms"]),
            root_real=root_real,
            llm=llm,
            llm_full_tb=llm_full_tb,
            include_phase_durations=True,
        )
    if plan.get("runtestloop_handled"):
        return _finish_runtestloop_handled_plan(
            plan,
            root_real=root_real,
            backend_label=backend_label,
            enable_cov=enable_cov,
            cov_branch=cov_branch,
            emit_test_cases=emit_test_cases,
            emit_progress=emit_progress,
            plan_hit=plan_hit,
            llm=llm,
            llm_full_tb=llm_full_tb,
            cov_sources=cov_sources,
            cov_paths=cov_paths,
        )

    from _pytest.outcomes import Exit as _PytestExit, Skipped, XFailed
    from _pytest.python import Class

    cfg = plan["cfg"]
    sess = plan["sess"]
    parent_base = plan["parent_base"]
    all_items = plan["all_items"]
    units = plan["units"]
    pinned_w0 = plan["pinned_w0"]
    direct_single = plan["direct_single"]
    direct_plans = plan.get("direct_plans") or [None] * len(all_items)
    base_direct_warn_filters = plan.get("base_direct_warn_filters")
    eff_maxfail = int(plan.get("eff_maxfail", 0) or 0)
    prev_lf_set: set[str] = set(prev_lastfailed) if prev_lastfailed else set()
    item_retry_policies = plan.get("item_retry_policies") or [(0, 0.0)] * len(all_items)
    compiled_only_rerun = plan.get("compiled_only_rerun") or []
    s_direct = plan["s_direct"]
    t_direct = plan["t_direct"]
    zero_arg_setup = plan["zero_arg_setup"]
    zero_arg_teardown = plan["zero_arg_teardown"]

    if not units and not pinned_w0:
        _safe_emit(
            emit_progress,
            {
                "phase": "collected",
                "total": 0,
                "workers": 1,
                "backend": backend_label,
                "plan_hit": plan_hit,
            },
        )
        cov_lines_0 = _normalize_cov_hits(plan.get("import_cov") or {}, root_real, cov_sources, cov_paths) if enable_cov else {}
        br_arcs_0 = (
            _normalize_branch_arcs(plan.get("import_branches") or {}, root_real, cov_sources, cov_paths)
            if (enable_cov and cov_branch)
            else {}
        )
        cov_resolved_0 = _collect_cov_resolved_sources(root_real, cov_sources, cov_paths) if enable_cov else {}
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
            "cov_files_hit": len(cov_lines_0),
            "cov_lines_hit": sum(len(v) for v in cov_lines_0.values()),
            "cov_file_lines": cov_lines_0,
            "branch_arcs": br_arcs_0,
            "cov_resolved_sources": cov_resolved_0,
            "dyn_reach": {},
            "file_durations_ms": {},
            "reruns": 0,
            "flaky": 0,
            "test_cases": [dict(tc) for tc in (plan.get("collect_skipped_cases") or ())] if emit_test_cases else [],
            "collect_ms": plan["collect_ms"],
            "exec_ms": 0.0,
            "sym_cases": 0,
            "direct_cases": 0,
            "maxfail_reached": False,
            "cleared_lastfailed": [],
            "report_header_lines": _collect_report_header_lines(cfg, root_real),
            "terminal_summary_lines": _collect_terminal_summary_lines(
                cfg, root_real, passed=0, failed=0, skipped=0, failures=[]
            ),
        }

    # Do not fork if OS lacks fork or background threads exist (`Threads > 1`).
    run_uid = uuid.uuid4().hex
    requested_workers = max(1, int(n_workers))
    if (
        prewarm_cexts
        and requested_workers >= 2
        and (len(units) + (1 if pinned_w0 else 0)) >= 2
        and not plan.get("cap_workers_one", False)
    ):
        _prewarm_fork_cexts(root, prewarm_cexts)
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

        _safe_emit(
            emit_progress,
            {
                "phase": "collected",
                "total": int(plan.get("total_cases", len(all_items))),
                "workers": 1,
                "backend": "inproc-serial",
                "plan_hit": plan_hit,
            },
        )
        spool_env = _SubprocessSpoolEnv(
            root_real,
            enable_cov=enable_cov,
            active=(enable_cov or track_dyn_reach),
            cov_branch=cov_branch,
            cov_paths=cov_paths,
            cov_sources=cov_sources,
        )
        serial_tmp = tempfile.mkdtemp(prefix=f"ryjin_run_{os.getpid()}_")
        serial_active_path = os.path.join(serial_tmp, "active_w0.txt")
        serial_tc_path = os.path.join(serial_tmp, "tc_w0.jsonl") if emit_test_cases else None
        _HOST_CTX.active_tmp_dirs.add(serial_tmp)
        _HOST_CTX.active_status_paths[0] = serial_active_path
        try:
            with spool_env:
                if subproc_zygote_mgr is not None:
                    subproc_zygote_mgr.start_control_loop()
                if timeout_sec is not None or _HOST_CTX.lifeline_fd >= 0:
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
                                    snapshot_update=snapshot_update,
                                    emit_test_cases=emit_test_cases,
                                    cov_sources=cov_sources,
                                    cov_paths=cov_paths,
                                    emit_progress=emit_progress,
                                    maxfail_limit=eff_maxfail,
                                    prev_lastfailed=prev_lf_set,
                                    expect_red=expect_red,
                                    capture_durations=capture_durations,
                                    durations_n=durations_n,
                                    durations_min=durations_min,
                                    worker_id_label=("master" if requested_workers <= 1 else "gw0"),
                                    testrun_uid=run_uid,
                                    set_xdist_env=False,
                                    requested_workers=requested_workers,
                                    cov_branch=cov_branch,
                                    no_fast_asgi=no_fast_asgi,
                                    subproc_zygote_cfg=subproc_zygote_cfg,
                                    replay_record=replay_record,
                                    async_io_concurrency=async_io_concurrency,
                                    hermetic_async_files=hermetic_async_files,
                                    cov_context=cov_context,
                                    active_status_path=serial_active_path,
                                    tc_stream_path=serial_tc_path,
                                )
                            )
                        except BaseException as exc:
                            err_box.append(exc)

                    th = threading.Thread(target=_run_serial, daemon=True)
                    _HOST_CTX.active_worker_threads[0] = th
                    th.start()
                    deadline_s = (
                        (time.monotonic() + max(0.0, timeout_sec))
                        if timeout_sec is not None
                        else None
                    )
                    step_s = 0.001
                    while th.is_alive():
                        if _check_lifeline_eof():
                            _terminate_and_cleanup_host(signal.SIGTERM, "parent terminated")
                        if deadline_s is not None:
                            rem_s = deadline_s - time.monotonic()
                            if rem_s <= 0.0:
                                break
                            wait_s = min(step_s, rem_s)
                        else:
                            wait_s = step_s
                        th.join(timeout=wait_s)
                        if step_s < 0.02:
                            step_s = min(0.02, step_s * 2.0)
                    _HOST_CTX.active_worker_threads.pop(0, None)
                    if th.is_alive():
                        nid_s, el_s = _read_active_worker_status(serial_active_path, time.time())
                        up_s, us_s, uf_s, utcs_s = _read_partial_worker_test_cases(serial_tc_path)
                        return _make_timeout_response(
                            backend_label="inproc-serial",
                            actual_workers=1,
                            timeout_sec=float(timeout_sec or 0.0),
                            collect_ms=plan["collect_ms"],
                            t_exec0=t_exec0,
                            sym_cases=plan["sym_cases"],
                            direct_cases=plan["direct_cases"],
                            force_daemon_exit=True,
                            unfinished_workers=[(0, nid_s, el_s)],
                            root_real=root_real,
                            emit_test_cases=emit_test_cases,
                            partial_passed=up_s,
                            partial_skipped=us_s,
                            partial_failures=uf_s,
                            partial_test_cases=utcs_s,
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
                        snapshot_update=snapshot_update,
                        emit_test_cases=emit_test_cases,
                        cov_sources=cov_sources,
                        cov_paths=cov_paths,
                        emit_progress=emit_progress,
                        maxfail_limit=eff_maxfail,
                        prev_lastfailed=prev_lf_set,
                        expect_red=expect_red,
                        capture_durations=capture_durations,
                        durations_n=durations_n,
                        durations_min=durations_min,
                        worker_id_label=("master" if requested_workers <= 1 else "gw0"),
                        testrun_uid=run_uid,
                        set_xdist_env=False,
                        requested_workers=requested_workers,
                        cov_branch=cov_branch,
                        no_fast_asgi=no_fast_asgi,
                        subproc_zygote_cfg=subproc_zygote_cfg,
                        replay_record=replay_record,
                        async_io_concurrency=async_io_concurrency,
                        hermetic_async_files=hermetic_async_files,
                        cov_context=cov_context,
                        active_status_path=serial_active_path,
                    )

                merged_cov_s: dict[str, set[int]] = (
                    {k: set(v) for k, v in (plan.get("import_cov") or {}).items()} if enable_cov else {}
                )
                for k, v in part["cov"].items():
                    merged_cov_s.setdefault(k, set()).update(v)
                merged_branches_s: dict[str, set[tuple[int, int]]] = (
                    {k: set(v) for k, v in (plan.get("import_branches") or {}).items()}
                    if (enable_cov and cov_branch)
                    else {}
                )
                for k, v in (part.get("branch_arcs") or {}).items():
                    merged_branches_s.setdefault(k, set()).update(v)
                merged_reach_s: dict[str, set[str]] = {
                    k: set(v) for k, v in (part.get("dyn_reach") or {}).items()
                }
                spool_env.merge_into(merged_cov_s, merged_reach_s, merged_branches_s if cov_branch else None)
                _run_rtl_finishers_with_cov(
                    list(plan.pop("rtl_wrapper_finishers", ())),
                    root_real=root_real,
                    enable_cov=enable_cov,
                    cov_sources=cov_sources,
                    cov_paths=cov_paths,
                    cov_branch=cov_branch,
                    merged_cov=merged_cov_s,
                    merged_branches=merged_branches_s,
                )
                if subproc_zygote_mgr is not None:
                    subproc_zygote_mgr.stop_control_loop()
        finally:
            _HOST_CTX.active_worker_threads.pop(0, None)
            _HOST_CTX.active_status_paths.pop(0, None)
            _HOST_CTX.active_tmp_dirs.discard(serial_tmp)
            shutil.rmtree(serial_tmp, ignore_errors=True)

        cov_file_lines_s = _normalize_cov_hits(merged_cov_s, root_real, cov_sources, cov_paths) if enable_cov else {}
        branch_arcs_s = (
            _normalize_branch_arcs(merged_branches_s, root_real, cov_sources, cov_paths)
            if (enable_cov and cov_branch)
            else {}
        )
        cov_resolved_s = _collect_cov_resolved_sources(root_real, cov_sources, cov_paths) if enable_cov else {}
        dyn_reach_s = _normalize_dyn_reach(merged_reach_s)
        durations_s = {k: round(v, 2) for k, v in sorted((part.get("file_durations_ms") or {}).items())}
        probes_s = _finalize_probes(list(part.get("probes") or ()), max_hits)
        res_serial = {
            "ok": True,
            "backend_used": "inproc-serial",
            "workers_used": 1,
            "passed": part["passed"],
            "failed": len(part["failures"]),
            "skipped": part["skipped"],
            "failures": part["failures"],
            "probes": probes_s,
            "snapshot_updates": list(part.get("snapshot_updates") or ()),
            "cov_files_hit": len(cov_file_lines_s),
            "cov_lines_hit": sum(len(v) for v in cov_file_lines_s.values()),
            "cov_file_lines": cov_file_lines_s,
            "branch_arcs": branch_arcs_s,
            "cov_resolved_sources": cov_resolved_s,
            "dyn_reach": dyn_reach_s,
            "file_durations_ms": durations_s,
            "reruns": int(part.get("reruns", 0)),
            "flaky": int(part.get("flaky", 0)),
            "test_cases": list(part.get("test_cases") or ()),
            "collect_ms": plan["collect_ms"],
            "exec_ms": part["ms"],
            "sym_cases": plan["sym_cases"],
            "direct_cases": plan["direct_cases"],
            "maxfail_reached": bool(part.get("maxfail_reached", False)),
            "cleared_lastfailed": list(part.get("cleared_lastfailed") or ()),
            "collected_test_files": list(plan.get("collected_test_files") or ()),
            "phase_durations": list(part.get("phase_durations") or ()),
            "hidden_durations": int(part.get("hidden_durations", 0)),
            "replay_capsules": list(part.get("replay_capsules") or ()),
            "replay_collection_symbols": list(plan.get("collection_symbols") or ()),
            "report_header_lines": list(plan.get("report_header_lines") or ()),
            "terminal_summary_lines": list(part.get("terminal_summary_lines") or ()),
        }
        if part.get("session_exit_code") is not None:
            res_serial["session_exit_code"] = int(part["session_exit_code"])
            if part.get("session_exit_reason"):
                res_serial["session_exit_reason"] = part["session_exit_reason"]
        return res_serial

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

    actual_workers = (
        1
        if plan.get("cap_workers_one", False)
        else max(1, min(n_workers, max(1, len(units) + (1 if pinned_w0 else 0))))
    )
    _safe_emit(
        emit_progress,
        {
            "phase": "collected",
            "total": int(plan.get("total_cases", len(all_items))),
            "workers": actual_workers,
            "backend": backend_label,
            "plan_hit": plan_hit,
        },
    )
    shm = mmap.mmap(-1, 64)
    # Layout: 0..4 next unit index, 4..8 shared failure count, 8 abort flag byte.
    shm.write(b"\x00" * 12)
    shm.seek(0)

    tmp_dir = tempfile.mkdtemp(prefix=f"ryjin_run_{os.getpid()}_")
    _HOST_CTX.active_tmp_dirs.add(tmp_dir)
    active_status_paths = {
        w: os.path.join(tmp_dir, f"active_w{w}.txt") for w in range(actual_workers)
    }
    active_next_u_paths = {
        w: os.path.join(tmp_dir, f"next_u_w{w}.txt") for w in range(actual_workers)
    }
    tc_stream_paths = {
        w: (os.path.join(tmp_dir, f"tc_w{w}.jsonl") if emit_test_cases else None)
        for w in range(actual_workers)
    }
    _HOST_CTX.active_status_paths.update(active_status_paths)
    short_worker_base: Path | None = None
    if (
        sys.platform == "darwin"
        and parent_base is not None
        and not getattr(getattr(cfg, "option", None), "basetemp", None)
        and len(tempfile.gettempdir()) >= 65
    ):
        try:
            short_worker_base = Path(tempfile.mkdtemp(prefix="ryj_", dir="/tmp")).resolve()
            _HOST_CTX.active_tmp_dirs.add(str(short_worker_base))
            # Preserve the user's primary GID on macOS (`/tmp` defaults to group `wheel`).
            try:
                os.chown(short_worker_base, -1, os.getgid())
            except OSError:
                pass
        except OSError:
            short_worker_base = None
    lock_path = os.path.join(tmp_dir, "queue.lock")
    open(lock_path, "w").close()
    finish_lock_path = os.path.join(tmp_dir, "finish.lock")
    open(finish_lock_path, "w").close()
    serialize_finish = bool(plan.get("has_custom_sessionfinish", False))
    update_env_test = enable_cov or track_dyn_reach

    spool_env = _SubprocessSpoolEnv(
        root_real,
        enable_cov=enable_cov,
        active=(enable_cov or track_dyn_reach),
        cov_branch=cov_branch,
        cov_paths=cov_paths,
        cov_sources=cov_sources,
    )

    pids: list[int] = []
    w_files: list[str] = []
    statuses: list[int] = []
    tot_pass = 0
    tot_skip = 0
    tot_reruns = 0
    tot_flaky = 0
    any_maxfail = False
    session_exit_code: int | None = None
    session_exit_reason: str | None = None
    merged_cleared_lf: set[str] = set()
    all_failures: list[dict[str, Any]] = []
    merged_cov: dict[str, set[int]] = (
        {k: set(v) for k, v in (plan.get("import_cov") or {}).items()} if enable_cov else {}
    )
    merged_branches: dict[str, set[tuple[int, int]]] = (
        {k: set(v) for k, v in (plan.get("import_branches") or {}).items()}
        if (enable_cov and cov_branch)
        else {}
    )
    merged_dyn_reach: dict[str, set[str]] = {}
    merged_durations: dict[str, float] = {}
    max_worker_exec_ms = 0.0
    all_probes: list[dict[str, Any]] = []
    all_snapshot_updates: list[dict[str, Any]] = []
    all_test_cases: list[dict[str, Any]] = []
    all_phase_durs: list[list[Any]] = []
    all_replay_capsules: list[dict[str, Any]] = []
    tot_hidden_durs = 0
    worker_errors: list[str] = []
    timed_out_resp: dict[str, Any] | None = None
    prog_r_fd = -1
    prog_w_fd = -1
    prog_reader: threading.Thread | None = None

    try:
        with spool_env:
            if emit_progress is not None:
                prog_r_fd, prog_w_fd = os.pipe()

            sys.stdout.flush()
            sys.stderr.flush()
            sz_ctrl_fd = subproc_zygote_mgr.ctrl_fileno() if subproc_zygote_mgr is not None else None

            for w in range(actual_workers):
                wf = os.path.join(tmp_dir, f"w{w}.pkl")
                w_files.append(wf)
                pid = os.fork()
                if pid == 0:
                    _restore_child_signal_handlers()
                    if _USE_COLD_LIFELINE:
                        _redirect_worker_stderr(f"{wf}.child_stderr")
                    if sz_ctrl_fd is not None:
                        try:
                            os.close(sz_ctrl_fd)
                        except OSError:
                            pass
                    lf = None
                    active_tracker = _WorkerActiveTracker(active_status_paths[w])
                    probe_mgr: _RyjinProbeManager | None = None
                    cov_ctrl: _ScopedCoverageController | None = None
                    child_prog_w = prog_w_fd
                    prog_batcher: _ProgressBatcher | None = None
                    try:
                        if prog_r_fd >= 0:
                            os.close(prog_r_fd)
                        if child_prog_w >= 0:
                            def _write_prog_pipe(ev: dict[str, Any]) -> None:
                                raw_ev = dict(ev)
                                fval = raw_ev.get("file", "")
                                if isinstance(fval, str) and len(fval) > 200:
                                    raw_ev["file"] = fval[-200:]
                                line_b = (json.dumps(raw_ev, ensure_ascii=False) + "\n").encode("utf-8")
                                # Stay under POSIX PIPE_BUF (512B minimum) so writes remain atomic across children.
                                if len(line_b) > 512:
                                    raw_ev["file"] = ""
                                    line_b = (json.dumps(raw_ev, ensure_ascii=False) + "\n").encode("utf-8")
                                os.write(child_prog_w, line_b)

                            prog_batcher = _ProgressBatcher(_write_prog_pipe)

                        import warnings as _w
                        with _w.catch_warnings():
                            _w.simplefilter("ignore", DeprecationWarning)
                            asyncio.set_event_loop(None)
                        _apply_worker_thread_caps(requested_workers)
                        # Open lock file AFTER fork() so each child owns a distinct kernel open file description.
                        lf = open(lock_path, "r+")
                        lock_fd = lf.fileno()

                        if parent_base is not None and hasattr(cfg, "_tmp_path_factory"):
                            wbase = (
                                (short_worker_base / f"w{w}")
                                if short_worker_base is not None
                                else (parent_base / f"gw{w}")
                            )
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

                        cov_hits: dict[str, set[int]] = {}
                        branch_arcs: dict[str, set[tuple[int, int]]] = {}
                        dyn_reach: dict[str, set[str]] = {}
                        file_durations_ms: dict[str, float] = {}
                        active_test_rel = [""]
                        last_env_rel = [""]
                        item_hit_project = [False]
                        cov_ctrl = _ScopedCoverageController(
                            root_real=root_real,
                            cov_sources=cov_sources,
                            enable_cov=enable_cov,
                            track_dyn_reach=track_dyn_reach,
                            active_test_rel=active_test_rel,
                            cov_hits=cov_hits,
                            dyn_reach=dyn_reach,
                            track_project_hit=bool(llm or expect_red),
                            item_hit_project=item_hit_project,
                            cov_branch=cov_branch,
                            branch_arcs=branch_arcs,
                            cov_paths=cov_paths,
                            replay_record=replay_record,
                            basetemp=str(parent_base) if parent_base is not None else None,
                        )
                        cov_ctrl.install()
                        sz_mod = _install_subproc_zygote_hook(subproc_zygote_cfg)
                        replay_capsules: list[dict[str, Any]] = []
                        fast_asgi_enabled = (not no_fast_asgi) and os.environ.get("RYJIN_NO_FAST_ASGI") != "1"
                        if fast_asgi_enabled:
                            _install_fast_asgi_hook(no_fast_asgi=False)
                        _set_fast_asgi_worker_active(fast_asgi_enabled)

                        counts = [0, int(plan.get("collect_skipped", 0)) if w == 0 else 0, 0]
                        failures: list[dict[str, Any]] = []
                        reruns_total = 0
                        flaky_total = 0
                        maxfail_reached = False
                        child_exit_code: int | None = None
                        child_exit_reason: str | None = None
                        cleared_lastfailed: set[str] = set()
                        last_item_box: list[Any] = [None]
                        init_test_cases: list[dict[str, Any]] = (
                            [dict(tc) for tc in (plan.get("collect_skipped_cases") or ())]
                            if (emit_test_cases and w == 0)
                            else []
                        )
                        tc_stream: _FlushingTestCaseList | None = (
                            _FlushingTestCaseList(init_test_cases, tc_stream_paths[w])
                            if (emit_test_cases and tc_stream_paths[w])
                            else None
                        )
                        test_cases: list[dict[str, Any]] = (
                            tc_stream if tc_stream is not None else init_test_cases
                        )
                        tc_sink = test_cases if emit_test_cases else None
                        junit_log_pass = _junit_log_pass_enabled(cfg, emit_test_cases)
                        pending_fail_refs: dict[tuple[str, str], dict[str, Any]] = {}
                        async_runner_box: list[Any] = [None]
                        phase_durations: list[tuple[float, str, str]] = []
                        hidden_durations = [0]
                        eff_dur_min = max(0.0, float(durations_min))
                        eff_dur_n = int(durations_n) if durations_n is not None else 0

                        def _record_phase_dur(dur_s: float, when: str, node_id: str) -> None:
                            if not capture_durations:
                                return
                            if dur_s < eff_dur_min:
                                hidden_durations[0] += 1
                                return
                            phase_durations.append((round(dur_s * 1000.0, 3), when, node_id))

                        _phase_cb = _record_phase_dur if capture_durations else None
                        sess.testsfailed = 0
                        sess.shouldfail = False
                        sess.shouldstop = False
                        wid_label = "master" if requested_workers <= 1 else f"gw{w}"
                        _apply_worker_xdist_identity(
                            cfg,
                            sess,
                            wid_label=wid_label,
                            run_uid=run_uid,
                            set_env=True,
                            requested_workers=requested_workers,
                        )

                        def _build_fail_entry(report: Any, prefix_txt: str = "", track_pending: bool = True) -> dict[str, Any]:
                            raw_txt = getattr(report, "longreprtext", None) or str(report.longrepr)
                            if prefix_txt:
                                raw_txt = f"{prefix_txt}{raw_txt}"
                            msg = _format_llm_longrepr_text(raw_txt, root_real) if (llm and not llm_full_tb) else raw_txt
                            sec_txt = _format_report_sections(report, compact=(llm and not llm_full_tb))
                            if sec_txt:
                                msg = f"{msg.rstrip()}\n{sec_txt.rstrip()}"
                            when = getattr(report, "when", "call")
                            stage = when if when in ("collect", "setup", "call", "teardown") else "call"
                            exc_type_name = _extract_exc_type_from_report(report, raw_txt, stage)
                            entry: dict[str, Any] = {
                                "node_id": report.nodeid,
                                "duration_ms": round(getattr(report, "duration", 0.0) * 1000.0, 2),
                                "stage": stage,
                                "exc_type": exc_type_name,
                                "hit_project_code": bool(item_hit_project[0]) if stage != "collect" else False,
                                "longrepr": _scrub_secrets_in_text(msg),
                            }
                            if _is_first_party_missing_symbol(exc_type_name, None, raw_txt, root_real):
                                entry["first_party_missing_symbol"] = True
                            if capture_locals:
                                entry["locals"] = None
                            if track_pending:
                                pending_fail_refs[(report.nodeid, when)] = entry
                            return entry

                        def _check_abort() -> bool:
                            nonlocal maxfail_reached
                            if child_exit_code is not None or shm[9] != 0:
                                return True
                            if maxfail_reached:
                                return True
                            if eff_maxfail > 0 and shm[8] != 0:
                                maxfail_reached = True
                                return True
                            return False

                        def _record_final_failure(delta: int) -> bool:
                            nonlocal maxfail_reached
                            if delta <= 0 or eff_maxfail <= 0:
                                return False
                            fcntl.flock(lock_fd, fcntl.LOCK_EX)
                            try:
                                shm.seek(4)
                                cur = struct.unpack("i", shm.read(4))[0]
                                nxt = cur + int(delta)
                                shm.seek(4)
                                shm.write(struct.pack("i", nxt))
                                if nxt >= eff_maxfail:
                                    shm[8] = 1
                                    shm.seek(0)
                                    shm.write(struct.pack("i", len(units)))
                                    maxfail_reached = True
                            finally:
                                fcntl.flock(lock_fd, fcntl.LOCK_UN)
                            return maxfail_reached

                        class Rec:
                            def __init__(self) -> None:
                                self.active: dict[str, Any] | None = None
                                self.build_fail_entry = _build_fail_entry

                            def begin_attempt(self) -> dict[str, Any]:
                                pending_fail_refs.clear()
                                self.active = _new_attempt_state()
                                return self.active

                            def end_attempt(self) -> None:
                                self.active = None
                                pending_fail_refs.clear()

                            def pytest_runtest_logreport(self, report: Any) -> None:
                                if self.active is not None:
                                    _record_attempt_report(self.active, report, _build_fail_entry, record_phase_fn=_phase_cb)
                                    return
                                if type(report).__name__ == "SubtestReport":
                                    if report.failed:
                                        failures.append(_build_fail_entry(report, track_pending=False))
                                        if prog_batcher is not None:
                                            prog_batcher.record(failed=1, file=active_test_rel[0])
                                        _record_final_failure(1)
                                    elif report.skipped:
                                        counts[1] += 1
                                        if prog_batcher is not None:
                                            prog_batcher.record(skipped=1, file=active_test_rel[0])
                                    return
                                if _phase_cb is not None and getattr(report, "when", "") in ("setup", "call", "teardown"):
                                    _phase_cb(float(getattr(report, "duration", 0.0) or 0.0), report.when, report.nodeid)
                                if report.when == "call":
                                    if report.outcome == "passed":
                                        counts[0] += 1
                                        if prog_batcher is not None:
                                            prog_batcher.record(passed=1, file=active_test_rel[0])
                                    elif report.outcome == "skipped":
                                        counts[1] += 1
                                        if prog_batcher is not None:
                                            prog_batcher.record(skipped=1, file=active_test_rel[0])
                                    elif report.outcome == "xfailed":
                                        counts[2] += 1
                                        if prog_batcher is not None:
                                            prog_batcher.record(skipped=1, file=active_test_rel[0])
                                    else:
                                        failures.append(_build_fail_entry(report))
                                        if prog_batcher is not None:
                                            prog_batcher.record(failed=1, file=active_test_rel[0])
                                        _record_final_failure(1)
                                elif report.when in ("setup", "teardown") and report.skipped:
                                    if hasattr(report, "wasxfail"):
                                        counts[2] += 1
                                    else:
                                        counts[1] += 1
                                    if prog_batcher is not None:
                                        prog_batcher.record(skipped=1, file=active_test_rel[0])
                                elif report.failed:
                                    failures.append(_build_fail_entry(report, prefix_txt=f"error_{report.when}: "))
                                    if prog_batcher is not None:
                                        prog_batcher.record(failed=1, file=active_test_rel[0])
                                    _record_final_failure(1)

                            def pytest_exception_interact(self, node: Any, call: Any, report: Any) -> None:
                                if not report.failed or getattr(call, "excinfo", None) is None:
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
                                if entry is not None:
                                    entry["exc_type"] = getattr(exc_type, "__name__", str(exc_type))
                                    extra_secrets = _collect_tb_secret_values(tb, root_real) if tb is not None else set()
                                    if _is_first_party_missing_symbol(exc_type, exc_val, str(entry.get("longrepr") or ""), root_real):
                                        entry["first_party_missing_symbol"] = True
                                    if tb is not None:
                                        if _tb_hits_project_code(tb, root_real):
                                            entry["hit_project_code"] = True
                                        if llm and not llm_full_tb:
                                            sec_txt = _format_report_sections(report, compact=True)
                                            entry["longrepr"] = _format_llm_traceback(exc_type, exc_val, tb, root_real)
                                            if sec_txt:
                                                entry["longrepr"] = f"{entry['longrepr'].rstrip()}\n{sec_txt.rstrip()}"
                                        if capture_locals:
                                            entry["locals"] = _extract_tb_locals(tb, root_real, secret_sink=extra_secrets)
                                    _scrub_failure_entry(entry, extra_secrets)
                                if self.active is not None:
                                    _record_attempt_exception(self.active, entry, exc_type, exc_val)
                                tb = None
                                exc_val = None

                        rec = Rec()
                        rec._ryjin_internal_token = _INTERNAL_PLUGIN_TOKEN
                        timeout_plug = _make_native_timeout_plugin(cfg)
                        cfg.pluginmanager.register(rec, f"ryjin_rec_{w}")
                        cfg.pluginmanager.register(timeout_plug, f"ryjin_timeout_{w}")
                        devnull_out = io.StringIO()
                        devnull_err = io.StringIO()
                        fork_fd_cap = _make_direct_fd_capture(cfg, in_subinterpreter=False)

                        def claim_unit() -> int:
                            if shm[9] != 0 or (eff_maxfail > 0 and shm[8] != 0):
                                return len(units)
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

                        hyp_plugin_loaded = bool(plan.get("hyp_plugin_loaded", False))
                        eff_async_io_conc = max(1, int(async_io_concurrency or 1))
                        hermetic_async_set = _norm_hermetic_paths(
                            hermetic_async_files
                            if hermetic_async_files is not None
                            else plan.get("hermetic_async_files")
                        )
                        extra_cli_args_plan = plan.get("extra_cli_args") or ()
                        has_cov_context_flag = (
                            bool(cov_context)
                            or bool(plan.get("cov_context"))
                            or bool(getattr(getattr(cfg, "option", None), "cov_context", None))
                            or bool(getattr(getattr(cfg, "option", None), "ryjin_cov_context", None))
                            or any(
                                a == "--cov-context" or a.startswith("--cov-context=")
                                for a in extra_cli_args_plan
                            )
                        )
                        lane1_batch_allowed = (
                            eff_async_io_conc > 1
                            and bool(hermetic_async_set)
                            and not replay_record
                            and not has_cov_context_flag
                            and not emit_test_cases
                            and eff_maxfail <= 0
                            and not probes
                            and not expect_red
                            and plan.get("randomly_seed") is None
                            and not s_direct
                            and not t_direct
                            and not snapshot_update
                        )

                        def _can_direct(idx: int) -> bool:
                            dp = direct_plans[idx]
                            if not (
                                direct_single[idx]
                                and dp is not None
                                and not (hyp_plugin_loaded and "hypothesis" in sys.modules)
                            ):
                                return False
                            if dp[0] and any(st[1] in ("async_val", "async_gen") for st in dp[5]):
                                t_sec, t_method, t_fo = _resolve_item_timeout(all_items[idx], cfg)
                                if t_sec is not None and t_sec > 0.0 and t_fo and not _can_use_signal_timeout(t_method):
                                    return False
                            return True

                        def _can_batch_item(idx: int, rel_path: str) -> bool:
                            if not lane1_batch_allowed or rel_path not in hermetic_async_set:
                                return False
                            if not _can_direct(idx):
                                return False
                            dp = direct_plans[idx]
                            if dp is None or len(dp) < 11 or not bool(dp[10]):
                                return False
                            if item_retry_policies[idx][0] != 0:
                                return False
                            if _resolve_item_timeout(all_items[idx], cfg)[0] is not None:
                                return False
                            return True

                        def next_after_unit(next_u_idx: int) -> Any:
                            if next_u_idx >= len(units):
                                return None
                            nkind, npayload = units[next_u_idx]
                            if nkind == "sym" or not npayload:
                                return sess
                            first_idx = npayload[0]
                            return sess if _can_direct(first_idx) else all_items[first_idx]

                        def run_std_indices(indices: list[int], unit_next: Any = None) -> None:
                            nonlocal reruns_total, flaky_total
                            pos_i = 0
                            n_indices = len(indices)
                            while pos_i < n_indices:
                                if _check_abort():
                                    break
                                k = indices[pos_i]
                                it = all_items[k]
                                last_item_box[0] = it
                                rel_it = _normalize_rel_posix(str(it.path), root_real)
                                active_test_rel[0] = rel_it
                                if update_env_test and rel_it != last_env_rel[0]:
                                    os.environ["RYJIN_ACTIVE_TEST_FILE"] = rel_it
                                    last_env_rel[0] = rel_it
                                if lane1_batch_allowed and _can_batch_item(k, rel_it):
                                    end_i = pos_i + 1
                                    while end_i < n_indices:
                                        k2 = indices[end_i]
                                        rel2 = _normalize_rel_posix(str(all_items[k2].path), root_real)
                                        if rel2 != rel_it or not _can_batch_item(k2, rel2):
                                            break
                                        end_i += 1
                                    if end_i - pos_i >= 2:
                                        batch_slice = indices[pos_i:end_i]
                                        last_item_box[0] = all_items[batch_slice[-1]]
                                        cov_ctrl.reset_item_project_hit()
                                        active_tracker.set_active(all_items[batch_slice[0]].nodeid)
                                        orig_out, orig_err = sys.stdout, sys.stderr
                                        sys.stdout, sys.stderr = devnull_out, devnull_err
                                        try:
                                            _run_direct_async_batch(
                                                batch_indices=batch_slice,
                                                rel_it=rel_it,
                                                all_items=all_items,
                                                direct_plans=direct_plans,
                                                cfg=cfg,
                                                sess=sess,
                                                root_real=root_real,
                                                llm=llm,
                                                llm_full_tb=llm_full_tb,
                                                capture_locals=capture_locals,
                                                Skipped=Skipped,
                                                XFailed=XFailed,
                                                async_io_concurrency=eff_async_io_conc,
                                                async_runner_box=async_runner_box,
                                                counts=counts,
                                                failures=failures,
                                                cleared_lastfailed=cleared_lastfailed,
                                                prev_lf_set=prev_lf_set,
                                                file_durations_ms=file_durations_ms,
                                                prog_batcher=prog_batcher,
                                                record_phase_fn=_phase_cb,
                                                base_warn_filters=base_direct_warn_filters,
                                                item_hit_project=item_hit_project,
                                                record_final_failure_fn=_record_final_failure,
                                            )
                                        finally:
                                            active_tracker.clear()
                                            sys.stdout, sys.stderr = orig_out, orig_err
                                            _reset_capture_bufs(devnull_out, devnull_err)
                                        pos_i = end_i
                                        continue
                                t_it0 = time.perf_counter()
                                prev_fail_len = len(failures)
                                prev_ok_total = counts[0] + counts[1] + counts[2]
                                cov_ctrl.reset_item_project_hit()
                                active_tracker.set_active(it.nodeid)
                                try:
                                    if _can_direct(k):
                                        cls_p = it.getparent(Class)
                                        nxt = all_items[indices[pos_i + 1]] if pos_i + 1 < n_indices else unit_next
                                        orig_out, orig_err = sys.stdout, sys.stderr
                                        sys.stdout, sys.stderr = devnull_out, devnull_err
                                        if fork_fd_cap is not None:
                                            fork_fd_cap.enter()
                                        td_skips: list[str] = []
                                        try:
                                            call_outcome, fail_entries = _run_direct_item(
                                                it=it,
                                                direct_plan=direct_plans[k],
                                                cfg=cfg,
                                                sess=sess,
                                                cls_p=cls_p,
                                                nxt=nxt,
                                                s_direct=s_direct,
                                                t_direct=t_direct,
                                                root_real=root_real,
                                                llm=llm,
                                                llm_full_tb=llm_full_tb,
                                                capture_locals=capture_locals,
                                                t_it0=t_it0,
                                                Skipped=Skipped,
                                                XFailed=XFailed,
                                                item_hit_project=item_hit_project,
                                                async_runner_box=async_runner_box,
                                                record_phase_fn=_phase_cb,
                                                base_warn_filters=base_direct_warn_filters,
                                                test_cases_out=tc_sink,
                                                devnull_out=devnull_out,
                                                devnull_err=devnull_err,
                                                junit_log_pass=junit_log_pass,
                                                td_skip_sink=td_skips,
                                                fd_cap=fork_fd_cap,
                                            )
                                        finally:
                                            sys.stdout, sys.stderr = orig_out, orig_err
                                            if devnull_out.tell():
                                                devnull_out.seek(0)
                                                devnull_out.truncate(0)
                                            if devnull_err.tell():
                                                devnull_err.seek(0)
                                                devnull_err.truncate(0)
                                        if call_outcome == "passed":
                                            counts[0] += 1
                                            if prog_batcher is not None:
                                                prog_batcher.record(passed=1, file=rel_it)
                                        elif call_outcome == "skipped":
                                            counts[1] += 1
                                            if prog_batcher is not None:
                                                prog_batcher.record(skipped=1, file=rel_it)
                                        elif call_outcome == "xfailed":
                                            counts[2] += 1
                                            if prog_batcher is not None:
                                                prog_batcher.record(skipped=1, file=rel_it)
                                        for td_sk_kind in td_skips:
                                            counts[2 if td_sk_kind == "xfailed" else 1] += 1
                                            if prog_batcher is not None:
                                                prog_batcher.record(skipped=1, file=rel_it)
                                        for fe in fail_entries:
                                            failures.append(fe)
                                            if prog_batcher is not None:
                                                prog_batcher.record(failed=1, file=rel_it)
                                            _record_final_failure(1)
                                    else:
                                        if fork_fd_cap is not None:
                                            fork_fd_cap.exit()
                                        fnames = getattr(it, "fixturenames", ())
                                        uses_pytester = "pytester" in fnames or "testdir" in fnames
                                        restore_xdist = False
                                        if uses_pytester:
                                            os.environ.pop("PYTEST_XDIST_WORKER", None)
                                            os.environ.pop("PYTEST_XDIST_TESTRUNUID", None)
                                            restore_xdist = requested_workers > 1
                                        try:
                                            nxt_idx = indices[pos_i + 1] if pos_i + 1 < n_indices else None
                                            if nxt_idx is not None:
                                                nxt = sess if _can_direct(nxt_idx) else all_items[nxt_idx]
                                            else:
                                                nxt = unit_next
                                            item_reruns, item_delay = item_retry_policies[k]
                                            if item_reruns > 0 or emit_test_cases:
                                                r_inc, f_inc = _run_item_with_retry(
                                                    cfg=cfg,
                                                    sess=sess,
                                                    it=it,
                                                    nxt=nxt,
                                                    rec=rec,
                                                    item_reruns=item_reruns,
                                                    item_delay=item_delay,
                                                    compiled_only_rerun=compiled_only_rerun,
                                                    emit_test_cases=emit_test_cases,
                                                    root_real=root_real,
                                                    counts=counts,
                                                    failures=failures,
                                                    test_cases=test_cases,
                                                    prog_batcher=prog_batcher,
                                                    item_rel=rel_it,
                                                    item_hit_project=item_hit_project,
                                                )
                                                reruns_total += r_inc
                                                flaky_total += f_inc
                                                n_new_fails = len(failures) - prev_fail_len
                                                if n_new_fails > 0:
                                                    _record_final_failure(n_new_fails)
                                            else:
                                                try:
                                                    cfg.hook.pytest_runtest_protocol(item=it, nextitem=nxt)
                                                except _PytestExit:
                                                    raise
                                                except BaseException as _proto_exc:
                                                    if type(_proto_exc) is KeyboardInterrupt:
                                                        raise
                                                    if len(failures) == prev_fail_len:
                                                        tb_p = _proto_exc.__traceback__
                                                        msg_p = (
                                                            _format_llm_traceback(type(_proto_exc), _proto_exc, tb_p, root_real)
                                                            if (llm and not llm_full_tb)
                                                            else "".join(traceback.format_exception(type(_proto_exc), _proto_exc, tb_p))
                                                        )
                                                        fe_p = {
                                                            "node_id": it.nodeid,
                                                            "duration_ms": round((time.perf_counter() - t_it0) * 1000.0, 2),
                                                            "stage": "call",
                                                            "exc_type": type(_proto_exc).__name__,
                                                            "hit_project_code": bool(
                                                                (item_hit_project and item_hit_project[0])
                                                                or _tb_hits_project_code(tb_p, root_real)
                                                            ),
                                                            "longrepr": msg_p,
                                                        }
                                                        _scrub_failure_entry(fe_p, _collect_tb_secret_values(tb_p, root_real))
                                                        failures.append(fe_p)
                                                        if prog_batcher is not None:
                                                            prog_batcher.record(failed=1, file=rel_it)
                                                        _record_final_failure(1)
                                                    try:
                                                        sess._setupstate.teardown_exact(nxt)
                                                    except BaseException:
                                                        pass
                                        finally:
                                            if restore_xdist:
                                                os.environ["PYTEST_XDIST_WORKER"] = wid_label
                                                if run_uid:
                                                    os.environ["PYTEST_XDIST_TESTRUNUID"] = str(run_uid)
                                finally:
                                    active_tracker.clear()
                                    dt_ms = (time.perf_counter() - t_it0) * 1000.0
                                    _record_item_duration(file_durations_ms, rel_it, it, dt_ms)
                                    _clear_item_memory(it)
                                    if prev_lf_set:
                                        if rel_it in prev_lf_set:
                                            cleared_lastfailed.add(rel_it)
                                        if len(failures) == prev_fail_len and (counts[0] + counts[1] + counts[2]) > prev_ok_total:
                                            if it.nodeid in prev_lf_set:
                                                cleared_lastfailed.add(it.nodeid)
                                pos_i += 1

                        active_rec_state: list[Any] = [None]

                        def _flush_active_replay_f(
                            exc_info: tuple[Any, Any, Any] = (None, None, None),
                        ) -> None:
                            _flush_active_replay_recorder(
                                active_rec_state,
                                counts=counts,
                                failures=failures,
                                reruns_total=reruns_total,
                                flaky_total=flaky_total,
                                test_cases=test_cases,
                                phase_durations=phase_durations,
                                cleared_lastfailed=cleared_lastfailed,
                                replay_capsules=replay_capsules,
                                all_items=all_items,
                                sess=sess,
                                exc_info=exc_info,
                            )

                        def _run_file_unit_f(indices: list[int], unit_next: Any = None) -> None:
                            if not indices:
                                return
                            if not replay_record:
                                run_std_indices(indices, unit_next)
                                _clear_module_requests([all_items[idx_m] for idx_m in indices], not sess._setupstate.stack)
                                return
                            groups_by_rel: list[tuple[str, list[int]]] = []
                            for idx_r in indices:
                                r_rel = _normalize_rel_posix(str(all_items[idx_r].path), root_real)
                                if groups_by_rel and groups_by_rel[-1][0] == r_rel:
                                    groups_by_rel[-1][1].append(idx_r)
                                else:
                                    groups_by_rel.append((r_rel, [idx_r]))
                            for g_pos, (g_rel, g_idxs) in enumerate(groups_by_rel):
                                nxt_after = all_items[groups_by_rel[g_pos + 1][1][0]] if g_pos + 1 < len(groups_by_rel) else unit_next
                                _enter_replay_group(
                                    active_rec_state,
                                    g_rel,
                                    g_idxs,
                                    root_real=root_real,
                                    cov_ctrl=cov_ctrl,
                                    enable_cov=enable_cov,
                                    cov_branch=cov_branch,
                                    parent_base=parent_base,
                                    plan=plan,
                                    counts=counts,
                                    failures=failures,
                                    reruns_total=reruns_total,
                                    flaky_total=flaky_total,
                                    test_cases=test_cases,
                                    phase_durations=phase_durations,
                                    cleared_lastfailed=cleared_lastfailed,
                                    replay_capsules=replay_capsules,
                                    all_items=all_items,
                                    sess=sess,
                                )
                                run_std_indices(g_idxs, nxt_after)

                        pending_u: int | None = None
                        next_u_path = active_next_u_paths[w]

                        def _set_prefetched_u(val: int | None) -> None:
                            try:
                                if val is None or val >= len(units):
                                    if os.path.exists(next_u_path):
                                        os.unlink(next_u_path)
                                else:
                                    with open(next_u_path, "w", encoding="ascii") as _nuf:
                                        _nuf.write(str(val))
                            except OSError:
                                pass

                        try:
                            try:
                                if w == 0 and pinned_w0 and not _check_abort():
                                    pending_u = claim_unit()
                                    _set_prefetched_u(pending_u)
                                    _run_file_unit_f(pinned_w0, next_after_unit(pending_u))
                                    if prog_batcher is not None:
                                        prog_batcher.flush(force=True)

                                curr_u = len(units) if _check_abort() else (claim_unit() if pending_u is None else pending_u)
                                _set_prefetched_u(None)
                                while curr_u < len(units) and not _check_abort():
                                    next_u = claim_unit()
                                    _set_prefetched_u(next_u)
                                    ukind, upayload = units[curr_u]
                                    if ukind == "sym":
                                        _flush_active_replay_f()
                                        if sess._setupstate.stack:
                                            sess._setupstate.teardown_exact(sess)
                                        vc = all_items[upayload]
                                        last_item_box[0] = vc
                                        rel_vc = _normalize_rel_posix(str(vc.path), root_real)
                                        active_test_rel[0] = rel_vc
                                        if update_env_test and rel_vc != last_env_rel[0]:
                                            os.environ["RYJIN_ACTIVE_TEST_FILE"] = rel_vc
                                            last_env_rel[0] = rel_vc
                                        orig_out, orig_err = sys.stdout, sys.stderr
                                        sys.stdout, sys.stderr = devnull_out, devnull_err
                                        t_sym0 = time.perf_counter()
                                        active_tracker.set_active(vc.nodeid)
                                        try:
                                            p_a, s_a, x_a, f_a = _run_symbolic_group(
                                                vc,
                                                call_setup,
                                                call_teardown,
                                                root_real=root_real,
                                                llm=llm,
                                                llm_full_tb=llm_full_tb,
                                                capture_locals=capture_locals,
                                                should_abort_fn=_check_abort if eff_maxfail > 0 else None,
                                                on_fail_fn=_record_final_failure if eff_maxfail > 0 else None,
                                                prev_lastfailed_set=prev_lf_set if prev_lf_set else None,
                                                cleared_out=cleared_lastfailed if prev_lf_set else None,
                                                rel_vc=rel_vc,
                                                item_hit_project=item_hit_project,
                                                test_cases_out=tc_sink,
                                                devnull_out=devnull_out,
                                                devnull_err=devnull_err,
                                                junit_log_pass=junit_log_pass,
                                            )
                                            counts[0] += p_a
                                            counts[1] += s_a
                                            counts[2] += x_a
                                            if f_a:
                                                failures.extend(f_a)
                                            if prog_batcher is not None:
                                                prog_batcher.record(
                                                    passed=p_a,
                                                    failed=len(f_a),
                                                    skipped=s_a + x_a,
                                                    file=rel_vc,
                                                )
                                        finally:
                                            active_tracker.clear()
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
                                        _run_file_unit_f(upayload, next_after_unit(next_u))
                                    if prog_batcher is not None:
                                        prog_batcher.flush(force=True)
                                    if _check_abort():
                                        break
                                    curr_u = next_u
                                    _set_prefetched_u(None)
                            finally:
                                _flush_active_replay_f(sys.exc_info())
                        except _PytestExit as _exit_exc:
                            child_exit_code = _pytest_exit_code(_exit_exc)
                            child_exit_reason = _scrub_secrets_in_text(
                                str(getattr(_exit_exc, "msg", None) or _exit_exc or ""),
                                _collect_exc_secret_values(_exit_exc, root_real),
                            )
                            shm[9] = 1
                            fcntl.flock(lock_fd, fcntl.LOCK_EX)
                            try:
                                shm.seek(0)
                                shm.write(struct.pack("i", len(units)))
                            finally:
                                fcntl.flock(lock_fd, fcntl.LOCK_UN)

                        _teardown_session_safely(cfg, sess, last_item_box[0], _build_fail_entry, failures)
                        if fork_fd_cap is not None:
                            fork_fd_cap.close()
                        active_tracker.clear()
                        active_tracker.close()
                        if tc_stream is not None:
                            tc_stream.close()
                        _set_fast_asgi_worker_active(False)
                        _cleanup_fast_asgi_tls()
                        if async_runner_box[0] is not None:
                            try:
                                async_runner_box[0].close()
                            except Exception:
                                pass
                            async_runner_box[0] = None
                        if capture_durations and eff_dur_n > 0 and len(phase_durations) > eff_dur_n:
                            phase_durations = heapq.nlargest(eff_dur_n, phase_durations)
                        if prog_batcher is not None:
                            prog_batcher.flush(force=True)
                        if cov_ctrl is not None:
                            cov_ctrl.uninstall()
                            cov_ctrl = None
                        if sz_mod is not None:
                            sz_mod.install_popen_hook(None)
                        if probe_mgr is not None:
                            collected_probes = probe_mgr.results()
                            probe_mgr.uninstall()
                            probe_mgr = None
                        else:
                            collected_probes = []
                        if serialize_finish:
                            with open(finish_lock_path, "r+") as flf:
                                fcntl.flock(flf.fileno(), fcntl.LOCK_EX)
                                try:
                                    _eff_sf_exit = child_exit_code if child_exit_code is not None else (1 if failures else 0)
                                    cfg.hook.pytest_sessionfinish(session=sess, exitstatus=_eff_sf_exit)
                                except (KeyboardInterrupt, SystemExit):
                                    raise
                                except _PytestExit as _sf_exit:
                                    child_exit_code = _pytest_exit_code(_sf_exit)
                                    child_exit_reason = _scrub_secrets_in_text(
                                        str(getattr(_sf_exit, "msg", None) or _sf_exit or ""),
                                        _collect_exc_secret_values(_sf_exit, root_real),
                                    )
                                except BaseException as _sf_exc:
                                    failures.append(_make_sessionfinish_failure(_sf_exc))
                                finally:
                                    try:
                                        _safe_unconfigure(cfg)
                                    finally:
                                        fcntl.flock(flf.fileno(), fcntl.LOCK_UN)
                        else:
                            try:
                                _eff_sf_exit = child_exit_code if child_exit_code is not None else (1 if failures else 0)
                                cfg.hook.pytest_sessionfinish(session=sess, exitstatus=_eff_sf_exit)
                            except (KeyboardInterrupt, SystemExit):
                                raise
                            except _PytestExit as _sf_exit:
                                child_exit_code = _pytest_exit_code(_sf_exit)
                                child_exit_reason = _scrub_secrets_in_text(
                                    str(getattr(_sf_exit, "msg", None) or _sf_exit or ""),
                                    _collect_exc_secret_values(_sf_exit, root_real),
                                )
                            except BaseException as _sf_exc:
                                failures.append(_make_sessionfinish_failure(_sf_exc))
                            finally:
                                _safe_unconfigure(cfg)
                        child_snap_updates = snap_mod._drain_records() if snap_mod is not None else []
                        if snap_mod is not None:
                            snap_mod._set_update_mode(False)
                        if lf is not None:
                            lf.close()
                        if child_prog_w >= 0:
                            try:
                                os.close(child_prog_w)
                            except OSError:
                                pass
                            child_prog_w = -1
                        Path(wf).write_bytes(
                            pickle.dumps((
                                counts[0],
                                counts[1],
                                counts[2],
                                failures,
                                cov_hits,
                                branch_arcs if (enable_cov and cov_branch) else {},
                                dyn_reach,
                                file_durations_ms,
                                collected_probes,
                                child_snap_updates,
                                reruns_total,
                                flaky_total,
                                list(test_cases),
                                bool(maxfail_reached),
                                sorted(cleared_lastfailed),
                                [[ms, w_s, nid] for ms, w_s, nid in phase_durations],
                                hidden_durations[0],
                                replay_capsules,
                                child_exit_code,
                                child_exit_reason,
                            ))
                        )
                        os._exit(0)
                    except BaseException as exc:
                        active_tracker.clear()
                        active_tracker.close()
                        _set_fast_asgi_worker_active(False)
                        _cleanup_fast_asgi_tls()
                        if async_runner_box[0] is not None:
                            try:
                                async_runner_box[0].close()
                            except Exception:
                                pass
                        if prog_batcher is not None:
                            try:
                                prog_batcher.flush(force=True)
                            except Exception:
                                pass
                        if child_prog_w >= 0:
                            try:
                                os.close(child_prog_w)
                            except OSError:
                                pass
                        if cov_ctrl is not None:
                            try:
                                cov_ctrl.uninstall()
                            except Exception:
                                pass
                        if probe_mgr is not None:
                            try:
                                probe_mgr.uninstall()
                            except Exception:
                                pass
                        scrubbed_crash: str | None = None
                        try:
                            crash_secrets = _collect_exc_secret_values(exc, root_real)
                            scrubbed_crash = _scrub_secrets_in_text(
                                f"{type(exc).__name__}: {exc}\n{traceback.format_exc()}",
                                crash_secrets,
                            )
                            Path(f"{wf}.err").write_text(scrubbed_crash, encoding="utf-8", errors="replace")
                        except Exception:
                            pass
                        try:
                            stderr_msg = (
                                f"ryjin worker {w} crashed: {scrubbed_crash}\n"
                                if scrubbed_crash is not None
                                else _scrub_secrets_in_text(
                                    f"ryjin worker {w} crashed: {exc}\n{traceback.format_exc()}\n"
                                )
                            )
                            sys.stderr.write(stderr_msg)
                            sys.stderr.flush()
                        except Exception:
                            pass
                        os._exit(2)
                else:
                    pids.append(pid)
                    _HOST_CTX.active_worker_pids[w] = pid

            if prog_w_fd >= 0:
                os.close(prog_w_fd)
                prog_w_fd = -1
            # Start background threads only after every `os.fork()` completes so workers fork single-threaded.
            if subproc_zygote_mgr is not None:
                subproc_zygote_mgr.start_control_loop()
            if prog_r_fd >= 0:
                read_fd = prog_r_fd
                prog_r_fd = -1

                def _read_prog_pipe() -> None:
                    try:
                        with os.fdopen(read_fd, "rb") as fh:
                            for raw_line in fh:
                                raw_line = raw_line.strip()
                                if not raw_line:
                                    continue
                                try:
                                    ev = json.loads(raw_line.decode("utf-8", "replace"))
                                    if isinstance(ev, dict):
                                        _safe_emit(emit_progress, ev)
                                except Exception:
                                    pass
                    except OSError:
                        pass

                prog_reader = threading.Thread(target=_read_prog_pipe, daemon=True)
                prog_reader.start()

            deadline = (time.monotonic() + max(0.0, timeout_sec)) if timeout_sec is not None else None
            pid_to_wid = {pid: w for w, pid in enumerate(pids)}
            if deadline is None and _HOST_CTX.lifeline_fd < 0:
                for pid in pids:
                    _, status = os.waitpid(pid, 0)
                    statuses.append(status)
                    _HOST_CTX.active_worker_pids.pop(pid_to_wid[pid], None)
            else:
                remaining = set(pids)
                pid_status: dict[int, int] = {}
                step = 0.0005
                while remaining:
                    for pid in list(remaining):
                        wpid, st = os.waitpid(pid, os.WNOHANG)
                        if wpid == pid:
                            pid_status[pid] = st
                            remaining.remove(pid)
                            _HOST_CTX.active_worker_pids.pop(pid_to_wid[pid], None)
                    if not remaining:
                        break
                    if _check_lifeline_eof():
                        _terminate_and_cleanup_host(signal.SIGTERM, "parent terminated")
                    if deadline is not None and time.monotonic() >= deadline:
                        unfinished_wids = sorted(pid_to_wid[pid] for pid in remaining)
                        unfinished_set = set(unfinished_wids)
                        now_to = time.time()
                        unfinished_info: list[tuple[int, str | None, float | None]] = []
                        for uw in unfinished_wids:
                            nid, el = _read_active_worker_status(active_status_paths[uw], now_to)
                            unfinished_info.append((uw, nid, el))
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
                            _HOST_CTX.active_worker_pids.pop(pid_to_wid[pid], None)
                        p_pass = 0
                        p_skip = 0
                        p_reruns = 0
                        p_flaky = 0
                        p_fails: list[dict[str, Any]] = []
                        p_tcs: list[dict[str, Any]] = []
                        for w, (pid, wf) in enumerate(zip(pids, w_files)):
                            if w in unfinished_set:
                                continue
                            st_w = pid_status.get(pid)
                            if st_w is None or not (os.WIFEXITED(st_w) and os.WEXITSTATUS(st_w) == 0):
                                continue
                            pw = Path(wf)
                            if not pw.is_file():
                                continue
                            try:
                                tup = pickle.loads(pw.read_bytes())
                                p_pass += int(tup[0])
                                p_skip += int(tup[1]) + int(tup[2])
                                p_fails.extend(tup[3] or ())
                                p_reruns += int(tup[10])
                                p_flaky += int(tup[11])
                                p_tcs.extend(tup[12] or ())
                            except Exception:
                                pass
                        if emit_test_cases:
                            for uw in unfinished_wids:
                                up, us, uf, utcs = _read_partial_worker_test_cases(tc_stream_paths[uw])
                                p_pass += up
                                p_skip += us
                                p_fails.extend(uf)
                                p_tcs.extend(utcs)
                        timed_out_resp = _make_timeout_response(
                            backend_label=backend_label,
                            actual_workers=actual_workers,
                            timeout_sec=float(timeout_sec or 0.0),
                            collect_ms=plan["collect_ms"],
                            t_exec0=t_exec0,
                            sym_cases=plan["sym_cases"],
                            direct_cases=plan["direct_cases"],
                            unfinished_workers=unfinished_info,
                            root_real=root_real,
                            emit_test_cases=emit_test_cases,
                            partial_passed=p_pass,
                            partial_skipped=p_skip,
                            partial_failures=p_fails,
                            partial_test_cases=p_tcs,
                            partial_reruns=p_reruns,
                            partial_flaky=p_flaky,
                        )
                        break
                    _wait_poll_slice(step)
                    if step < 0.01:
                        step = min(0.01, step * 2.0)
                if timed_out_resp is None:
                    statuses = [pid_status[pid] for pid in pids]

            if prog_reader is not None:
                prog_reader.join(timeout=1.0)
                prog_reader = None

            if timed_out_resp is None:
                def _read_worker_err_snippet(wf_path: str) -> str:
                    for suffix in (".err", ".child_stderr"):
                        err_p = Path(f"{wf_path}{suffix}")
                        if not err_p.is_file():
                            continue
                        try:
                            raw_err = err_p.read_text(encoding="utf-8", errors="replace").strip()
                        except OSError:
                            continue
                        if not raw_err:
                            continue
                        raw_err = _scrub_secrets_in_text(raw_err)
                        lines = [ln for ln in raw_err.splitlines() if ln.strip()]
                        head = " | ".join(lines[:6])
                        if len(head) > 600:
                            head = head[:597] + "..."
                        return f": {head}"
                    return ""

                crashed_fork_nids: list[str] = []
                crashed_prefetched_u: list[int] = []
                for w, (pid, status, wf) in enumerate(zip(pids, statuses, w_files)):
                    if not (os.WIFEXITED(status) and os.WEXITSTATUS(status) == 0) or not Path(wf).is_file():
                        sig = os.WTERMSIG(status) if os.WIFSIGNALED(status) else None
                        code = os.WEXITSTATUS(status) if os.WIFEXITED(status) else None
                        err_detail = _read_worker_err_snippet(wf)
                        crashed_nid, crashed_elapsed = _read_active_worker_status(
                            active_status_paths[w], time.time()
                        )
                        if crashed_nid is not None:
                            up, us, uf, utcs = _read_partial_worker_test_cases(tc_stream_paths[w])
                            tot_pass += up
                            tot_skip += us
                            all_failures.extend(uf)
                            all_test_cases.extend(utcs)
                            fe_c, tc_c = _make_worker_crash_failure_and_tc(
                                w,
                                pid,
                                code,
                                sig,
                                crashed_nid,
                                crashed_elapsed,
                                err_detail,
                                root_real,
                                emit_test_cases,
                            )
                            all_failures.append(fe_c)
                            if tc_c is not None and not any(tc.get("node_id") == crashed_nid for tc in utcs):
                                all_test_cases.append(tc_c)
                            crashed_fork_nids.append(crashed_nid)
                            try:
                                _nup = Path(active_next_u_paths[w])
                                if _nup.is_file():
                                    _pidx = int(_nup.read_text(encoding="ascii").strip())
                                    if 0 <= _pidx < len(units):
                                        crashed_prefetched_u.append(_pidx)
                            except (OSError, ValueError):
                                pass
                            continue
                        if not (os.WIFEXITED(status) and os.WEXITSTATUS(status) == 0):
                            worker_errors.append(
                                f"worker {w} (pid={pid}) exited abnormally (code={code}, signal={sig}){err_detail}"
                            )
                        else:
                            worker_errors.append(
                                f"worker {w} (pid={pid}) exited without writing result file{err_detail}"
                            )
                        continue
                    p_w = Path(wf)
                    try:
                        (
                            p_c,
                            s_c,
                            x_c,
                            f_l,
                            ch,
                            cbr,
                            dr,
                            fdurs,
                            cprobes,
                            csnaps,
                            creruns,
                            cflaky,
                            ctcs,
                            c_maxfail,
                            c_cleared_lf,
                            c_phase_durs,
                            c_hidden_durs,
                            c_replay_caps,
                            c_exit_code,
                            c_exit_reason,
                        ) = pickle.loads(p_w.read_bytes())
                    except Exception as exc:
                        worker_errors.append(
                            _scrub_secrets_in_text(f"worker {w} (pid={pid}) wrote invalid result: {exc}")
                        )
                        continue
                    tot_pass += p_c
                    tot_skip += s_c + x_c
                    tot_reruns += creruns
                    tot_flaky += cflaky
                    any_maxfail = any_maxfail or bool(c_maxfail)
                    if session_exit_code is None and c_exit_code is not None:
                        session_exit_code = int(c_exit_code)
                        session_exit_reason = c_exit_reason
                    merged_cleared_lf.update(c_cleared_lf or ())
                    all_failures.extend(f_l)
                    for fn, lines in ch.items():
                        merged_cov.setdefault(fn, set()).update(lines)
                    for fn, arcs in (cbr or {}).items():
                        merged_branches.setdefault(fn, set()).update(arcs)
                    for mod_rel, tset in dr.items():
                        merged_dyn_reach.setdefault(mod_rel, set()).update(tset)
                    w_exec_ms = sum(
                        float(ms)
                        for k, ms in fdurs.items()
                        if not str(k).startswith(("fn::", "node::", "xgroup::"))
                    )
                    if w_exec_ms > max_worker_exec_ms:
                        max_worker_exec_ms = w_exec_ms
                    for frel, ms in fdurs.items():
                        merged_durations[frel] = merged_durations.get(frel, 0.0) + float(ms)
                    all_probes.extend(cprobes)
                    all_snapshot_updates.extend(csnaps)
                    all_test_cases.extend(ctcs)
                    all_phase_durs.extend(c_phase_durs or ())
                    tot_hidden_durs += int(c_hidden_durs or 0)
                    all_replay_capsules.extend(c_replay_caps or ())

                if crashed_fork_nids and not worker_errors:
                    if subproc_zygote_mgr is not None:
                        subproc_zygote_mgr.stop_control_loop()
                    shm.seek(0)
                    cur_u_idx = struct.unpack("i", shm.read(4))[0]
                    shm.seek(0)
                    shm.write(struct.pack("i", len(units)))
                    pending_rep_units: list[tuple[str, Any]] = []
                    pending_rep_nids = list(crashed_fork_nids)
                    unclaimed_added = False
                    saved_plan_units = list(plan["units"])
                    saved_plan_pinned = list(plan["pinned_w0"])
                    cur_rep_units = list(saved_plan_units)
                    cur_rep_pinned = list(saved_plan_pinned)
                    max_f_respawns = min(8, max(1, len(all_items)))
                    rep_i = 0

                    class _RespawnQueue:
                        def __init__(self, seq: list[int]) -> None:
                            self._it = iter(seq)

                        def get(self) -> int:
                            return next(self._it, -1)

                    try:
                        while rep_i < max_f_respawns:
                            for cnid in pending_rep_nids:
                                matched_tail: list[int] = []
                                for pos_p, idx_p in enumerate(cur_rep_pinned):
                                    if all_items[idx_p].nodeid == cnid:
                                        matched_tail = list(cur_rep_pinned[pos_p + 1 :])
                                        break
                                if not matched_tail:
                                    for ukind_u, upayload_u in cur_rep_units:
                                        if ukind_u != "std":
                                            continue
                                        for pos_u, idx_u in enumerate(upayload_u):
                                            if all_items[idx_u].nodeid == cnid:
                                                matched_tail = list(upayload_u[pos_u + 1 :])
                                                break
                                        if matched_tail:
                                            break
                                if matched_tail:
                                    pending_rep_units.append(("std", matched_tail))
                            pending_rep_nids = []
                            if not unclaimed_added:
                                for _pf_u in crashed_prefetched_u:
                                    if 0 <= _pf_u < len(saved_plan_units):
                                        pending_rep_units.append(saved_plan_units[_pf_u])
                                pending_rep_units.extend(saved_plan_units[cur_u_idx:])
                                unclaimed_added = True
                            if not pending_rep_units or threading.active_count() != 1:
                                break
                            rep_w = actual_workers + rep_i
                            rep_i += 1
                            rep_wf = os.path.join(tmp_dir, f"w{rep_w}.pkl")
                            rep_active = os.path.join(tmp_dir, f"active_w{rep_w}.txt")
                            rep_tc = os.path.join(tmp_dir, f"tc_w{rep_w}.jsonl") if emit_test_cases else None
                            cur_rep_units = list(pending_rep_units)
                            cur_rep_pinned = []
                            plan["units"] = list(cur_rep_units)
                            plan["pinned_w0"] = []
                            sys.stdout.flush()
                            sys.stderr.flush()
                            rep_pid = os.fork()
                            if rep_pid == 0:
                                _restore_child_signal_handlers()
                                if _USE_COLD_LIFELINE:
                                    _redirect_worker_stderr(f"{rep_wf}.child_stderr")
                                try:
                                    part_r = _execute_shard_in_current_subinterp(
                                        plan=plan,
                                        root=root,
                                        wid=rep_w,
                                        work_q=_RespawnQueue(list(range(len(pending_rep_units))) + [-1]),
                                        enable_cov=enable_cov,
                                        finalize_session=True,
                                        track_dyn_reach=track_dyn_reach,
                                        llm=llm,
                                        llm_full_tb=llm_full_tb,
                                        capture_locals=capture_locals,
                                        probes=probes,
                                        probe_vars=probe_vars,
                                        max_hits=max_hits,
                                        snapshot_update=False,
                                        emit_test_cases=emit_test_cases,
                                        cov_sources=cov_sources,
                                        cov_paths=cov_paths,
                                        maxfail_limit=eff_maxfail,
                                        prev_lastfailed=prev_lf_set,
                                        expect_red=expect_red,
                                        capture_durations=capture_durations,
                                        durations_n=durations_n,
                                        durations_min=durations_min,
                                        worker_id_label=("master" if requested_workers <= 1 else f"gw{rep_w % requested_workers}"),
                                        testrun_uid=run_uid,
                                        set_xdist_env=(requested_workers > 1),
                                        requested_workers=requested_workers,
                                        cov_branch=cov_branch,
                                        no_fast_asgi=no_fast_asgi,
                                        subproc_zygote_cfg=None,
                                        replay_record=replay_record,
                                        async_io_concurrency=async_io_concurrency,
                                        hermetic_async_files=hermetic_async_files,
                                        cov_context=cov_context,
                                        active_status_path=rep_active,
                                        tc_stream_path=rep_tc,
                                    )
                                    Path(rep_wf).write_bytes(pickle.dumps(part_r))
                                    os._exit(0)
                                except BaseException as rep_exc:
                                    try:
                                        cr = _scrub_secrets_in_text(
                                            f"{type(rep_exc).__name__}: {rep_exc}\n{traceback.format_exc()}",
                                            _collect_exc_secret_values(rep_exc, root_real),
                                        )
                                        Path(f"{rep_wf}.err").write_text(cr, encoding="utf-8", errors="replace")
                                    except Exception:
                                        pass
                                    os._exit(2)
                            _, rep_status = os.waitpid(rep_pid, 0)
                            if not (os.WIFEXITED(rep_status) and os.WEXITSTATUS(rep_status) == 0) or not Path(rep_wf).is_file():
                                rep_sig = os.WTERMSIG(rep_status) if os.WIFSIGNALED(rep_status) else None
                                rep_code = os.WEXITSTATUS(rep_status) if os.WIFEXITED(rep_status) else None
                                rep_err = _read_worker_err_snippet(rep_wf)
                                rc_nid, rc_el = _read_active_worker_status(rep_active, time.time())
                                if rc_nid is not None:
                                    up, us, uf, utcs = _read_partial_worker_test_cases(rep_tc)
                                    tot_pass += up
                                    tot_skip += us
                                    all_failures.extend(uf)
                                    all_test_cases.extend(utcs)
                                    fe_r, tc_r = _make_worker_crash_failure_and_tc(
                                        rep_w,
                                        rep_pid,
                                        rep_code,
                                        rep_sig,
                                        rc_nid,
                                        rc_el,
                                        rep_err,
                                        root_real,
                                        emit_test_cases,
                                    )
                                    all_failures.append(fe_r)
                                    if tc_r is not None and not any(tc.get("node_id") == rc_nid for tc in utcs):
                                        all_test_cases.append(tc_r)
                                    pending_rep_units = []
                                    try:
                                        _rf_nup = Path(f"{rep_active}.next_u")
                                        if _rf_nup.is_file():
                                            _rf_pidx = int(_rf_nup.read_text(encoding="ascii").strip())
                                            if 0 <= _rf_pidx < len(cur_rep_units):
                                                pending_rep_units.extend(cur_rep_units[_rf_pidx:])
                                    except (OSError, ValueError):
                                        pass
                                    for uk_r, up_r in cur_rep_units:
                                        if uk_r != "std":
                                            continue
                                        for pos_r, idx_r in enumerate(up_r):
                                            if all_items[idx_r].nodeid == rc_nid and pos_r + 1 < len(up_r):
                                                pending_rep_nids.append(rc_nid)
                                                break
                                    if not pending_rep_nids and not pending_rep_units:
                                        break
                                    continue
                                worker_errors.append(
                                    f"worker {rep_w} (pid={rep_pid}) exited abnormally (code={rep_code}, signal={rep_sig}){rep_err}"
                                )
                                break
                            part_r = pickle.loads(Path(rep_wf).read_bytes())
                            tot_pass += int(part_r["passed"])
                            tot_skip += int(part_r["skipped"])
                            tot_reruns += int(part_r.get("reruns", 0))
                            tot_flaky += int(part_r.get("flaky", 0))
                            any_maxfail = any_maxfail or bool(part_r.get("maxfail_reached", False))
                            merged_cleared_lf.update(part_r.get("cleared_lastfailed") or ())
                            all_failures.extend(part_r["failures"])
                            for fn, lines in part_r["cov"].items():
                                merged_cov.setdefault(fn, set()).update(lines)
                            for fn, arcs in (part_r.get("branch_arcs") or {}).items():
                                merged_branches.setdefault(fn, set()).update(arcs)
                            for mod_rel, tset in (part_r.get("dyn_reach") or {}).items():
                                merged_dyn_reach.setdefault(mod_rel, set()).update(tset)
                            for frel, ms in (part_r.get("file_durations_ms") or {}).items():
                                merged_durations[frel] = merged_durations.get(frel, 0.0) + float(ms)
                            all_probes.extend(part_r.get("probes") or ())
                            all_snapshot_updates.extend(part_r.get("snapshot_updates") or ())
                            all_test_cases.extend(part_r.get("test_cases") or ())
                            all_phase_durs.extend(part_r.get("phase_durations") or ())
                            tot_hidden_durs += int(part_r.get("hidden_durations", 0))
                            all_replay_capsules.extend(part_r.get("replay_capsules") or ())
                            break
                    finally:
                        plan["units"] = saved_plan_units
                        plan["pinned_w0"] = saved_plan_pinned

                spool_env.merge_into(merged_cov, merged_dyn_reach, merged_branches if cov_branch else None)
    finally:
        _HOST_CTX.active_worker_pids.clear()
        for w in active_status_paths:
            _HOST_CTX.active_status_paths.pop(w, None)
        _HOST_CTX.active_tmp_dirs.discard(tmp_dir)
        if short_worker_base is not None:
            _HOST_CTX.active_tmp_dirs.discard(str(short_worker_base))
        if subproc_zygote_mgr is not None:
            subproc_zygote_mgr.stop_control_loop()
        if prog_w_fd >= 0:
            try:
                os.close(prog_w_fd)
            except OSError:
                pass
        if prog_r_fd >= 0:
            try:
                os.close(prog_r_fd)
            except OSError:
                pass
        if prog_reader is not None:
            prog_reader.join(timeout=1.0)
        shutil.rmtree(tmp_dir, ignore_errors=True)
        if short_worker_base is not None:
            shutil.rmtree(short_worker_base, ignore_errors=True)
        shm_aborted = bool(eff_maxfail > 0 and shm[8] != 0)
        shm.close()

    _run_rtl_finishers_with_cov(
        list(plan.pop("rtl_wrapper_finishers", ())),
        root_real=root_real,
        enable_cov=enable_cov,
        cov_sources=cov_sources,
        cov_paths=cov_paths,
        cov_branch=cov_branch,
        merged_cov=merged_cov,
        merged_branches=merged_branches,
    )

    if timed_out_resp is not None:
        return timed_out_resp

    if worker_errors:
        return {
            "ok": False,
            "error": "; ".join(worker_errors),
            "backend_used": backend_label,
            "workers_used": actual_workers,
        }

    cov_file_lines = _normalize_cov_hits(merged_cov, root_real, cov_sources, cov_paths) if enable_cov else {}
    branch_arcs_out = (
        _normalize_branch_arcs(merged_branches, root_real, cov_sources, cov_paths) if (enable_cov and cov_branch) else {}
    )
    cov_resolved_out = _collect_cov_resolved_sources(root_real, cov_sources, cov_paths) if enable_cov else {}
    dyn_reach_out = _normalize_dyn_reach(merged_dyn_reach)
    probes_out = _finalize_probes(all_probes, max_hits)
    durations_out = {k: round(v, 2) for k, v in sorted(merged_durations.items())}
    if os.environ.get("RYJIN_BENCH_METRICS") == "1":
        try:
            bm_dir = Path(root_real) / ".ryjin_cache"
            bm_dir.mkdir(parents=True, exist_ok=True)
            (bm_dir / "bench_metrics.json").write_text(
                json.dumps({"max_worker_exec_ms": round(max_worker_exec_ms, 2)}),
                encoding="utf-8",
            )
        except OSError:
            pass
    exec_ms = round((time.perf_counter() - t_exec0) * 1000.0, 2)
    maxfail_reached = any_maxfail or shm_aborted or (eff_maxfail > 0 and len(all_failures) >= eff_maxfail)
    report_header_lines = _collect_report_header_lines(cfg, root_real)
    terminal_summary_lines = _collect_terminal_summary_lines(
        cfg,
        root_real,
        passed=tot_pass,
        failed=len(all_failures),
        skipped=tot_skip,
        failures=all_failures,
    )
    res_fork = {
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
        "branch_arcs": branch_arcs_out,
        "cov_resolved_sources": cov_resolved_out,
        "dyn_reach": dyn_reach_out,
        "file_durations_ms": durations_out,
        "reruns": tot_reruns,
        "flaky": tot_flaky,
        "test_cases": all_test_cases,
        "collect_ms": plan["collect_ms"],
        "exec_ms": exec_ms,
        "sym_cases": plan["sym_cases"],
        "direct_cases": plan["direct_cases"],
        "maxfail_reached": bool(maxfail_reached),
        "cleared_lastfailed": sorted(merged_cleared_lf),
        "collected_test_files": list(plan.get("collected_test_files") or ()),
        "phase_durations": all_phase_durs,
        "hidden_durations": tot_hidden_durs,
        "replay_capsules": all_replay_capsules,
        "replay_collection_symbols": list(plan.get("collection_symbols") or ()),
        "report_header_lines": report_header_lines,
        "terminal_summary_lines": terminal_summary_lines,
    }
    if session_exit_code is not None:
        res_fork["session_exit_code"] = session_exit_code
        if session_exit_reason:
            res_fork["session_exit_reason"] = session_exit_reason
    return res_fork


_MAX_RPC_BYTES = 64 * 1024 * 1024
_MANIFEST_ALWAYS_SKIP_DIRS = frozenset({"__pycache__", "node_modules"})
_MANIFEST_ROOT_ONLY_SKIP_DIRS = frozenset({"target", "dist", "build", "docs", "site"})
_DAEMON_INTERNAL_ENV_KEYS = frozenset({
    "RYJIN_RPC_TOKEN",
    "PYTEST_DISABLE_PLUGIN_AUTOLOAD",
    "RYJIN_COLD_LIFELINE",
    "RYJIN_RUST_SUPERVISOR",
})
_LOCKFILE_NAMES = ("uv.lock", "poetry.lock", "pdm.lock")


def _compute_env_deps_stamp(root: Path) -> tuple[Any, ...]:
    """Snapshot `site-packages` `.dist-info` metadata and lockfiles to detect env changes."""
    locks: list[tuple[str, int, int]] = []
    try:
        with os.scandir(root) as it:
            for ent in it:
                name = ent.name
                if name in _LOCKFILE_NAMES or (name.startswith("requirements") and name.endswith(".txt")):
                    try:
                        st = ent.stat()
                        locks.append((name, st.st_mtime_ns, st.st_size))
                    except OSError:
                        pass
    except OSError:
        pass
    locks.sort()

    sp_dirs: list[str] = []
    seen_sp: set[str] = set()
    sys_paths_cfg = sysconfig.get_paths()
    cand_dirs: list[str] = [
        p for p in (sys_paths_cfg.get("purelib"), sys_paths_cfg.get("platlib")) if isinstance(p, str) and p
    ]
    for raw_p in sys.path:
        if isinstance(raw_p, str) and ("site-packages" in raw_p or "dist-packages" in raw_p):
            cand_dirs.append(raw_p)
    for d in cand_dirs:
        if not os.path.isdir(d):
            continue
        dk = _canonical_fs_key(d)
        if dk not in seen_sp:
            seen_sp.add(dk)
            sp_dirs.append(d)

    sp_entries: list[tuple[str, tuple[tuple[str, int], ...]]] = []
    for d in sorted(sp_dirs):
        dists: list[tuple[str, int]] = []
        try:
            with os.scandir(d) as it:
                for ent in it:
                    if ent.name.endswith((".dist-info", ".egg-info")):
                        try:
                            dists.append((ent.name, ent.stat().st_mtime_ns))
                        except OSError:
                            pass
        except OSError:
            pass
        dists.sort()
        sp_entries.append((d, tuple(dists)))

    return (tuple(locks), tuple(sp_entries))


def _collection_data_files_changed(data_files: dict[str, tuple[int, int]] | None) -> bool:
    if not data_files:
        return False
    for fp, old_st in data_files.items():
        try:
            st = os.stat(fp)
            if (st.st_mtime_ns, st.st_size) != old_st:
                return True
        except OSError:
            return True
    return False


def _compute_repo_py_manifest(
    root: Path,
    override_ini: list[str] | None = None,
    config_file: str | None = None,
) -> dict[str, tuple[int, int]]:
    """Fast stat snapshot of all first-party Python files, pytest configs, and dotenv files."""
    manifest: dict[str, tuple[int, int]] = {}
    for cfg_name in _CONFIG_FILES:
        cp = root / cfg_name
        if cp.is_file():
            try:
                st = os.stat(cp)
                manifest[str(cp)] = (st.st_mtime_ns, st.st_size)
            except OSError:
                pass
    if config_file:
        cfp = Path(config_file)
        if not cfp.is_absolute():
            cfp = root / cfp
        if cfp.is_file():
            try:
                st = os.stat(cfp)
                manifest[str(cfp)] = (st.st_mtime_ns, st.st_size)
            except OSError:
                pass
    env_files_cfg, _, _ = _parse_env_config(root, override_ini, config_file=config_file)
    env_candidates = [root / ".env"]
    for ef in env_files_cfg:
        ep = Path(ef)
        if not ep.is_absolute():
            ep = root / ep
        env_candidates.append(ep)
    for ep in env_candidates:
        if ep.is_file():
            try:
                st = os.stat(ep)
                manifest[str(ep)] = (st.st_mtime_ns, st.st_size)
            except OSError:
                pass
    root_str = str(root)
    for dirpath, dirnames, filenames in os.walk(root_str):
        rel_dir = os.path.relpath(dirpath, root_str).replace("\\", "/")
        is_root_level = rel_dir == "."
        kept_dirs: list[str] = []
        for dn in dirnames:
            if dn.startswith(".") or dn in _MANIFEST_ALWAYS_SKIP_DIRS:
                continue
            sub_path = os.path.join(dirpath, dn)
            if os.path.isfile(os.path.join(sub_path, "pyvenv.cfg")):
                continue
            if dn == "data" and (rel_dir == "tests" or rel_dir.startswith("tests/")):
                continue
            has_init = os.path.isfile(os.path.join(sub_path, "__init__.py"))
            if not has_init and is_root_level and dn in _MANIFEST_ROOT_ONLY_SKIP_DIRS:
                continue
            kept_dirs.append(dn)
        dirnames[:] = kept_dirs
        for fn in filenames:
            if fn.endswith(".py"):
                fp = os.path.join(dirpath, fn)
                try:
                    st = os.stat(fp)
                    manifest[fp] = (st.st_mtime_ns, st.st_size)
                except OSError:
                    pass
    return manifest


def _has_open_inet_sockets() -> bool:
    sock_cls = socket.socket
    for obj in gc.get_objects():
        try:
            if not issubclass(type(obj), sock_cls):
                continue
            if obj.fileno() >= 0 and obj.family in (socket.AF_INET, socket.AF_INET6):
                return True
        except BaseException:
            continue
    return False


def _prewarm_deps_only(
    root: Path,
    prewarm_cexts: list[str] | tuple[str, ...] | None = None,
    build_manifest: bool = True,
) -> dict[str, tuple[int, int]]:
    """Pre-warm pytest core and safe third-party packages without caching first-party modules."""
    _configure_sys_path(root)
    _prewarm_main_cext_imports()

    merged: list[str] = []
    seen: set[str] = set()
    for mod in (*(prewarm_cexts or ()), *_DEFAULT_SAFE_THIRD_PARTY_PREWARM):
        if isinstance(mod, str) and mod.strip() and mod.strip() not in seen:
            seen.add(mod.strip())
            merged.append(mod.strip())
    _prewarm_fork_cexts(root, merged)

    _configure_sys_path(root)
    gc.collect()
    if not build_manifest:
        return {}
    return _compute_repo_py_manifest(root)


def _unlink_stale_pycs(changed_paths: set[str]) -> None:
    """Remove bytecode caches for edited sources so same-second same-size writes recompile."""
    for fp in changed_paths:
        if not fp.endswith(".py"):
            continue
        for opt in ("", 1, 2):
            try:
                pyc = importlib.util.cache_from_source(fp, optimization=opt)
            except (NotImplementedError, ValueError, TypeError):
                continue
            try:
                os.unlink(pyc)
            except OSError:
                pass


def _evict_all_first_party_modules(root: Path) -> list[str]:
    root_str = os.path.normcase(os.path.realpath(str(root)))
    root_prefix = root_str if root_str.endswith(os.sep) else root_str + os.sep

    def _is_in_repo(path_val: Any) -> bool:
        if not isinstance(path_val, (str, os.PathLike)):
            return False
        try:
            raw = os.fspath(path_val)
        except TypeError:
            return False
        if not isinstance(raw, str) or not raw:
            return False
        mreal = os.path.normcase(os.path.realpath(raw))
        if not (mreal == root_str or mreal.startswith(root_prefix)):
            return False
        rel = mreal[len(root_prefix) :].replace("\\", "/") if mreal.startswith(root_prefix) else ""
        if rel:
            parts = rel.split("/")
            if any(p in _EXCLUDED_PATH_PARTS for p in parts):
                return False
        return True

    # Scan before popping because PEP 420 `_NamespacePath.__iter__` resolves `sys.modules[parent]`.
    to_evict: set[str] = set()
    for mname, mobj in list(sys.modules.items()):
        if mobj is None:
            continue
        mfile = getattr(mobj, "__file__", None)
        if _is_in_repo(mfile):
            to_evict.add(mname)
            continue
        mpath = getattr(mobj, "__path__", None)
        if mpath is not None:
            try:
                entries = list(mpath)
            except Exception:
                continue
            if any(_is_in_repo(e) for e in entries):
                to_evict.add(mname)
    if to_evict:
        prefixes = tuple(f"{p}." for p in to_evict)
        for mname in list(sys.modules.keys()):
            if mname.startswith(prefixes):
                to_evict.add(mname)
    evicted = sorted(to_evict)
    for mname in evicted:
        sys.modules.pop(mname, None)
    importlib.invalidate_caches()
    linecache.checkcache()
    return evicted


def _evict_changed_first_party_modules(root: Path, old_manifest: dict[str, tuple[int, int]], new_manifest: dict[str, tuple[int, int]]) -> list[str]:
    changed_paths = {
        fp for fp, stamp in new_manifest.items() if old_manifest.get(fp) != stamp
    } | (set(old_manifest.keys()) - set(new_manifest.keys()))
    if not changed_paths:
        return []
    _unlink_stale_pycs(changed_paths)
    return _evict_all_first_party_modules(root)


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
    expect_red = bool(req.get("expect_red", False))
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
    emit_test_cases = bool(req.get("emit_test_cases", False))
    reruns = max(0, int(req.get("reruns", 0)))
    reruns_delay = max(0.0, float(req.get("reruns_delay", 0.0)))
    only_rerun = list(req.get("only_rerun") or [])
    snapshot_warn_unused = bool(req.get("snapshot_warn_unused", False))
    snapshot_details = bool(req.get("snapshot_details", False))
    raw_maxfail = req.get("maxfail")
    maxfail = max(0, int(raw_maxfail)) if raw_maxfail is not None else None
    lf_active = bool(req.get("lf_active", False))
    ff_active = bool(req.get("ff_active", False))
    lf_nodeids: list[str] = list(req.get("lf_nodeids") or [])
    prev_lastfailed: list[str] = list(req.get("prev_lastfailed") or [])
    has_async_tests = bool(req.get("has_async_tests", False))
    capture_durations = bool(req.get("capture_durations", False))
    raw_dur_n = req.get("durations_n")
    durations_n = int(raw_dur_n) if raw_dur_n is not None else None
    durations_min = max(0.0, float(req.get("durations_min", 0.005)))
    extra_cli_args = [str(a) for a in (req.get("cli_args") or ()) if str(a).strip()]
    raw_log_lvl = req.get("log_cli_level")
    if raw_log_lvl and not any(
        a == "--log-cli-level" or a.startswith("--log-cli-level=") for a in extra_cli_args
    ):
        extra_cli_args.append(f"--log-cli-level={raw_log_lvl}")
    mutating_snap = _is_mutating_inline_snapshot_mode(inline_snapshot_mode)
    async_io_concurrency = max(1, int(req.get("async_io_concurrency", 1) or 1))
    hermetic_async_files = sorted(_norm_hermetic_paths(req.get("hermetic_async_files") or ()))
    raw_cov_ctx = req.get("cov_context")
    cov_context = str(raw_cov_ctx).strip() or None if raw_cov_ctx is not None else None
    prewarm_cexts = [
        str(m).strip()
        for m in (req.get("prewarm_cexts") or ())
        if isinstance(m, str) and m.strip()
    ]
    return {
        "targets": list(req.get("targets") or []),
        "keyword": req.get("keyword"),
        "markexpr": req.get("markexpr"),
        "workers": max(1, int(req.get("workers", 1))),
        "async_io_concurrency": async_io_concurrency,
        "hermetic_async_files": hermetic_async_files,
        "cov_context": cov_context,
        "prewarm_cexts": prewarm_cexts,
        "enable_cov": bool(req.get("cov", False)),
        "cov_branch": bool(req.get("cov_branch", False)),
        "no_fast_asgi": bool(req.get("no_fast_asgi", False)),
        "no_subproc_zygote": bool(req.get("no_subproc_zygote", False)) or _is_env_truthy("RYJIN_NO_SUBPROC_ZYGOTE"),
        "replay_record": bool(req.get("replay_record", False)),
        "extra_cli_args": extra_cli_args,
        "cov_sources": list(req.get("cov_sources") or []),
        "cov_paths": [list(g) for g in (req.get("cov_paths") or []) if isinstance(g, list)],
        "stream_progress": bool(req.get("stream_progress", False)),
        "track_dyn_reach": bool(req.get("track_dyn_reach", False)),
        "zero_assert": list(req.get("zero_assert_files") or []),
        "locked_files": list(req.get("stateful_order_locked_files") or []),
        "ignores": list(req.get("ignores") or []),
        "ignore_globs": list(req.get("ignore_globs") or []),
        "deselect": list(req.get("deselect") or []),
        "basetemp": req.get("basetemp"),
        "config_file": req.get("config_file"),
        "rootdir": req.get("rootdir"),
        "disable_warnings": bool(req.get("disable_warnings", False)),
        "import_mode": req.get("import_mode"),
        "no_src_path": bool(req.get("no_src_path", False)),
        "dist": req.get("dist"),
        "plugins": list(req.get("plugins") or []),
        "disable_plugin_autoload": (
            bool(req["disable_plugin_autoload"])
            if "disable_plugin_autoload" in req
            else _INITIAL_DISABLE_PLUGIN_AUTOLOAD
        ),
        "override_ini": list(req.get("override_ini") or []),
        "warnings_f": list(req.get("warnings") or []),
        "requested_backend": req.get("backend") or "auto",
        "timeout_sec": timeout_sec,
        "shard": shard,
        "resolved_seed": resolved_seed,
        "llm": llm,
        "llm_full_tb": llm_full_tb,
        "expect_red": expect_red,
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
        "emit_test_cases": emit_test_cases,
        "reruns": reruns,
        "reruns_delay": reruns_delay,
        "only_rerun": only_rerun,
        "snapshot_warn_unused": snapshot_warn_unused,
        "snapshot_details": snapshot_details,
        "maxfail": maxfail,
        "lf_active": lf_active,
        "ff_active": ff_active,
        "lf_nodeids": lf_nodeids,
        "prev_lastfailed": prev_lastfailed,
        "has_async_tests": has_async_tests,
        "uses_hypothesis": (
            bool(req["uses_hypothesis"]) if "uses_hypothesis" in req and req["uses_hypothesis"] is not None else None
        ),
        "capture_durations": capture_durations,
        "durations_n": durations_n,
        "durations_min": durations_min,
        "disable_direct_call": (
            llm_full_tb
            or bool(probes)
            or (resolved_seed is not None)
            or snapshot_update
            or mutating_snap
            or reruns > 0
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
    daemon_pep734_cext_incompatible = False
    manifest_gen = 0
    last_pep734_opts: dict[str, Any] | None = None
    last_pep734_key: tuple[Any, ...] | None = None
    conftest_hooks_cache: list[tuple[int, bool] | None] = [None]
    deps_stamp = _compute_env_deps_stamp(root)
    last_dist_info_fp: str | None = None
    daemon_base_env = {
        k: v for k, v in os.environ.items() if k not in _DAEMON_INTERNAL_ENV_KEYS
    }
    last_caller_env: dict[str, str] | None = None
    subproc_zygote_mgr: list[Any] = [None]

    def _ensure_sz_mgr_and_cfg(
        disabled: bool,
        prewarm_cexts: list[str] | None = None,
        subproc_cov: bool = False,
        cov_sources: list[str] | None = None,
    ) -> tuple[Any, dict[str, Any] | None]:
        if disabled or _is_env_truthy("RYJIN_NO_SUBPROC_ZYGOTE"):
            return None, None
        mgr = subproc_zygote_mgr[0]
        if mgr is None:
            mgr = _make_subproc_zygote_mgr(root, disabled=False, prewarm_cexts=prewarm_cexts)
            subproc_zygote_mgr[0] = mgr
            _HOST_CTX.sz_mgr = mgr
        if mgr is None:
            return None, None
        return mgr, mgr.prepare_config(
            prewarm_cexts=prewarm_cexts,
            subproc_cov=subproc_cov,
            cov_sources=cov_sources,
        )

    def _restart_sz_project() -> None:
        mgr = subproc_zygote_mgr[0]
        if mgr is not None:
            try:
                mgr.restart_project_server()
            except Exception:
                pass

    def _close_sz_mgr() -> None:
        mgr = subproc_zygote_mgr[0]
        if mgr is not None:
            subproc_zygote_mgr[0] = None
            if _HOST_CTX.sz_mgr is mgr:
                _HOST_CTX.sz_mgr = None
            try:
                mgr.close()
            except Exception:
                pass
    try:
        idle_ttl_sec = float(os.environ.get("RYJIN_DAEMON_IDLE_TTL", "900"))
    except ValueError:
        idle_ttl_sec = 900.0
    bg_lock = threading.Lock()
    bg_state: dict[str, Any] = {
        "thread": None,
        "cancel": None,
        "gen": -1,
        "key": None,
        "pool": None,
        "hits": 0,
    }

    def _get_conftest_hooks() -> bool:
        cached = conftest_hooks_cache[0]
        if cached is not None and cached[0] == manifest_gen:
            return cached[1]
        val = _repo_has_conftest_hooks(root)
        conftest_hooks_cache[0] = (manifest_gen, val)
        return val

    def _abort_wedged_daemon(conn: socket.socket | None = None) -> None:
        _unlink_cleanup()
        try:
            srv.close()
        except Exception:
            pass
        if conn is not None:
            try:
                _send_msg(conn, {"ok": False, "restart_daemon": True})
            except Exception:
                pass
            try:
                conn.shutdown(socket.SHUT_WR)
            except OSError:
                pass
            try:
                conn.close()
            except OSError:
                pass
        os._exit(0)

    def _pop_bg_prewarm(
        cancel_if_running: bool = False,
        cancel_join_timeout: float = 0.5,
    ) -> tuple[int, tuple[Any, ...] | None, SubInterpreterPlanPool | None, bool]:
        with bg_lock:
            th = bg_state["thread"]
            cancel = bg_state["cancel"]
            if cancel is not None and cancel_if_running:
                cancel.set()
        if th is not None:
            if cancel_if_running:
                th.join(timeout=cancel_join_timeout)
            else:
                th.join(timeout=3.0)
                if th.is_alive() and cancel is not None:
                    cancel.set()
                    th.join(timeout=0.2)
            if th.is_alive():
                return -1, None, None, True
        with bg_lock:
            pool = bg_state["pool"]
            p_gen = bg_state["gen"]
            p_key = bg_state["key"]
            bg_state["thread"] = None
            bg_state["cancel"] = None
            bg_state["pool"] = None
            bg_state["gen"] = -1
            bg_state["key"] = None
        return p_gen, p_key, pool, False

    def _harvest_bg_prewarm(
        expected_gen: int | None = None,
        expected_key: tuple[Any, ...] | None = None,
        install_if_match: bool = True,
        cancel_join_timeout: float = 0.5,
    ) -> bool:
        p_gen, p_key, pool, hung = _pop_bg_prewarm(
            cancel_if_running=not install_if_match,
            cancel_join_timeout=cancel_join_timeout,
        )
        if hung:
            return True
        _install_or_close_bg_pool(p_gen, p_key, pool, expected_gen, expected_key, install_if_match)
        return False

    def _install_or_close_bg_pool(
        p_gen: int,
        p_key: tuple[Any, ...] | None,
        pool: SubInterpreterPlanPool | None,
        expected_gen: int | None,
        expected_key: tuple[Any, ...] | None,
        install_if_match: bool,
    ) -> None:
        if pool is None:
            return
        if (
            install_if_match
            and p_gen == expected_gen
            and p_key == expected_key
            and expected_key is not None
            and expected_key not in subinterp_pools
            and not _collection_data_files_changed(getattr(pool, "collection_data_files", None))
        ):
            subinterp_pools[p_key] = pool
            with bg_lock:
                bg_state["hits"] += 1
        else:
            pool.close()

    def _start_bg_prewarm(my_gen: int, my_key: tuple[Any, ...], spec_opts: dict[str, Any]) -> None:
        if daemon_pep734_cext_incompatible or not _should_attempt_pep734(spec_opts["requested_backend"]):
            return
        if my_key in pep734_incompatible_keys:
            return
        cancel = threading.Event()
        with bg_lock:
            bg_state["cancel"] = cancel
            bg_state["gen"] = my_gen
            bg_state["key"] = my_key
            bg_state["pool"] = None

        def _worker() -> None:
            if cancel.is_set():
                return
            pool, col_err_resp, _fb_err = SubInterpreterPlanPool.create_and_boot(
                root=root,
                targets=spec_opts["targets"],
                keyword=spec_opts["keyword"],
                markexpr=spec_opts["markexpr"],
                zero_assert_files=spec_opts["zero_assert"],
                n_workers=spec_opts["workers"],
                ignores=spec_opts["ignores"],
                override_ini=spec_opts["override_ini"],
                warnings_filters=spec_opts["warnings_f"],
                shard=spec_opts["shard"],
                randomly_seed=spec_opts["resolved_seed"],
                stateful_order_locked_files=spec_opts["locked_files"],
                benchmark_disable=spec_opts["benchmark_disable"],
                benchmark_skip=spec_opts["benchmark_skip"],
                benchmark_only=spec_opts["benchmark_only"],
                disable_direct_call=spec_opts["disable_direct_call"],
                inline_snapshot_mode=spec_opts["inline_snapshot_mode"],
                has_empty_snapshot_call=spec_opts["has_empty_snapshot_call"],
                uses_inline_snapshot=spec_opts["uses_inline_snapshot"],
                snapshot_update=spec_opts["snapshot_update"],
                emit_test_cases=spec_opts["emit_test_cases"],
                reruns=spec_opts["reruns"],
                reruns_delay=spec_opts["reruns_delay"],
                only_rerun=spec_opts["only_rerun"],
                snapshot_warn_unused=spec_opts["snapshot_warn_unused"],
                snapshot_details=spec_opts["snapshot_details"],
                maxfail=spec_opts["maxfail"],
                lf_active=spec_opts["lf_active"],
                ff_active=spec_opts["ff_active"],
                lf_nodeids=spec_opts["lf_nodeids"],
                has_async_tests=spec_opts["has_async_tests"],
                capture_durations=spec_opts["capture_durations"],
                ignore_globs=spec_opts["ignore_globs"],
                deselect=spec_opts["deselect"],
                basetemp=spec_opts["basetemp"],
                config_file=spec_opts["config_file"],
                rootdir=spec_opts["rootdir"],
                disable_warnings=spec_opts["disable_warnings"],
                import_mode=spec_opts["import_mode"],
                dist=spec_opts["dist"],
                plugins=spec_opts["plugins"],
                disable_plugin_autoload=spec_opts["disable_plugin_autoload"],
                uses_hypothesis=spec_opts["uses_hypothesis"],
                enable_cov=spec_opts["enable_cov"],
                cov_branch=spec_opts["cov_branch"],
                cov_sources=spec_opts["cov_sources"],
                cov_paths=spec_opts["cov_paths"],
                no_fast_asgi=spec_opts["no_fast_asgi"],
                extra_cli_args=spec_opts["extra_cli_args"],
                replay_record=spec_opts["replay_record"],
                async_io_concurrency=spec_opts["async_io_concurrency"],
                hermetic_async_files=spec_opts["hermetic_async_files"],
                cov_context=spec_opts["cov_context"],
                no_src_path=spec_opts["no_src_path"],
            )
            if col_err_resp is not None or pool is None:
                if pool is not None:
                    pool.close()
                return
            if not pool.can_reuse or cancel.is_set():
                pool.close()
                return
            with bg_lock:
                if cancel.is_set() or bg_state["gen"] != my_gen or bg_state["key"] != my_key:
                    discard = pool
                else:
                    bg_state["pool"] = pool
                    discard = None
            if discard is not None:
                discard.close()

        th = threading.Thread(target=_worker, name="ryjin-bg-prewarm", daemon=True)
        with bg_lock:
            bg_state["thread"] = th
        th.start()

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

    def _daemon_teardown_socket() -> None:
        try:
            srv.close()
        except Exception:
            pass
        _unlink_cleanup()

    def _cleanup(*_: Any) -> None:
        _harvest_bg_prewarm(install_if_match=False)
        _close_all_subinterp_pools()
        _close_sz_mgr()
        _daemon_teardown_socket()
        os._exit(0)

    _HOST_CTX.daemon_cleanup_fn = _daemon_teardown_socket
    _install_host_signal_handlers(daemon_idle_exit_zero=True)
    srv.settimeout(0.2)
    last_idle_check = time.monotonic()
    last_rpc_at = last_idle_check
    last_run_at = last_idle_check

    def _maybe_check_idle_edits(min_interval: float) -> None:
        nonlocal manifest, manifest_gen, last_pep734_opts, last_pep734_key, last_idle_check
        now = time.monotonic()
        if (
            last_pep734_opts is None
            or last_pep734_key is None
            or daemon_pep734_cext_incompatible
            or (now - last_idle_check) < min_interval
        ):
            return
        last_idle_check = now
        try:
            idle_manifest = _compute_repo_py_manifest(
                root,
                override_ini=last_pep734_opts["override_ini"],
                config_file=last_pep734_opts["config_file"],
            )
            idle_changed = (
                {fp for fp, st in idle_manifest.items() if manifest.get(fp) != st}
                | (set(manifest.keys()) - set(idle_manifest.keys()))
            )
            if not idle_changed:
                return
            _unlink_stale_pycs(idle_changed)
            if _harvest_bg_prewarm(install_if_match=False, cancel_join_timeout=0.1):
                # Keep the daemon alive so status checks still respond and the next run replaces it cleanly.
                return
            _evict_all_first_party_modules(root)
            plan_cache.clear()
            _close_all_subinterp_pools()
            pep734_incompatible_keys.clear()
            changed_rels: set[str] = set()
            for fp in idle_changed:
                try:
                    changed_rels.add(os.path.relpath(fp, str(root)).replace("\\", "/"))
                except ValueError:
                    changed_rels.add(fp.replace("\\", "/"))
            manifest = idle_manifest
            manifest_gen += 1
            safe_opts = dict(last_pep734_opts)
            safe_opts["zero_assert"] = [
                z for z in safe_opts["zero_assert"] if z not in changed_rels
            ]
            if _should_prefer_cow_fork(safe_opts["requested_backend"], _get_conftest_hooks()):
                last_pep734_opts = None
                last_pep734_key = None
                return
            if any(_file_has_proc_global_hazard(fp) for fp in idle_changed):
                last_pep734_opts = None
                last_pep734_key = None
                return
            last_pep734_opts = safe_opts
            _start_bg_prewarm(manifest_gen, last_pep734_key, safe_opts)
        except Exception:
            pass

    while True:
        try:
            conn, _ = srv.accept()
        except socket.timeout:
            now_t = time.monotonic()
            if idle_ttl_sec > 0.0 and (now_t - last_rpc_at) >= idle_ttl_sec:
                _cleanup()
            idle_elapsed = now_t - last_run_at
            if idle_elapsed < 10.0:
                _maybe_check_idle_edits(0.5)
            elif idle_elapsed < 60.0:
                _maybe_check_idle_edits(2.0)
            continue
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
            last_rpc_at = time.monotonic()
            if req.get("idle_ttl_sec") is not None:
                try:
                    idle_ttl_sec = max(0.0, float(req["idle_ttl_sec"]))
                except (TypeError, ValueError):
                    pass
            cmd = req.get("cmd")
            if cmd == "status":
                _maybe_check_idle_edits(0.15)
                with bg_lock:
                    bg_ready = bg_state["pool"] is not None
                    bg_hits = int(bg_state["hits"])
                    bg_running = bool(bg_state["thread"] is not None and bg_state["thread"].is_alive())
                _send_msg(conn, {
                    "ok": True,
                    "pid": os.getpid(),
                    "root": str(root),
                    "boot_ms": boot_ms,
                    "cached_plans": len(plan_cache) + len(subinterp_pools),
                    "pep734_pools": len(subinterp_pools),
                    "pep734_supported": _pep734_ci is not None and sys.version_info >= (3, 14),
                    "gil_enabled": getattr(sys, "_is_gil_enabled", lambda: True)(),
                    "tracked_files": len(manifest),
                    "python": sys.version.split()[0],
                    "bg_prewarm_ready": bg_ready,
                    "bg_prewarm_running": bg_running,
                    "bg_prewarm_hits": bg_hits,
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
                last_run_at = time.monotonic()
                last_pep734_opts = None
                last_pep734_key = None
                send_lock = threading.Lock()
                bg_prewarm_after_send: tuple[int, tuple[Any, ...], dict[str, Any]] | None = None
                try:
                    t0 = time.perf_counter()
                    incoming_fp = req.get("dist_info_fingerprint")
                    if isinstance(incoming_fp, str) and incoming_fp:
                        if last_dist_info_fp is not None and incoming_fp != last_dist_info_fp:
                            _harvest_bg_prewarm(install_if_match=False)
                            _close_all_subinterp_pools()
                            _abort_wedged_daemon(conn)
                        last_dist_info_fp = incoming_fp
                    if _compute_env_deps_stamp(root) != deps_stamp:
                        _harvest_bg_prewarm(install_if_match=False)
                        _close_all_subinterp_pools()
                        _abort_wedged_daemon(conn)

                    new_manifest = _compute_repo_py_manifest(
                        root,
                        override_ini=req.get("override_ini"),
                        config_file=req.get("config_file"),
                    )
                    changed_files = (
                        {fp for fp, st in new_manifest.items() if manifest.get(fp) != st}
                        | (set(manifest.keys()) - set(new_manifest.keys()))
                    )
                    evicted: list[str] = []
                    if changed_files:
                        _unlink_stale_pycs(changed_files)
                        if _harvest_bg_prewarm(install_if_match=False):
                            _abort_wedged_daemon(conn)
                        evicted = _evict_changed_first_party_modules(root, manifest, new_manifest)
                        plan_cache.clear()
                        _close_all_subinterp_pools()
                        _restart_sz_project()
                        pep734_incompatible_keys.clear()
                        manifest = new_manifest
                        manifest_gen += 1

                    opts = _extract_run_options(root, req)
                    _sz_mgr, _sz_cfg = _ensure_sz_mgr_and_cfg(
                        opts["no_subproc_zygote"],
                        prewarm_cexts=opts["prewarm_cexts"],
                        subproc_cov=opts["enable_cov"],
                        cov_sources=opts["cov_sources"],
                    )
                    opts["subproc_zygote_mgr"] = _sz_mgr
                    opts["subproc_zygote_cfg"] = _sz_cfg
                    raw_caller_env = req.get("caller_env")
                    caller_env_changed = False
                    if isinstance(raw_caller_env, dict):
                        incoming_env = {
                            str(k): str(v)
                            for k, v in raw_caller_env.items()
                            if str(k) not in _DAEMON_INTERNAL_ENV_KEYS
                        }
                        if "disable_plugin_autoload" not in req and "PYTEST_DISABLE_PLUGIN_AUTOLOAD" in raw_caller_env:
                            opts["disable_plugin_autoload"] = bool(raw_caller_env["PYTEST_DISABLE_PLUGIN_AUTOLOAD"])
                        prev_env = last_caller_env if last_caller_env is not None else daemon_base_env
                        if incoming_env != prev_env:
                            _ENV_OVERLAY_MGR.restore_to_baseline()
                            for del_k in set(prev_env.keys()) - set(incoming_env.keys()):
                                os.environ.pop(del_k, None)
                            for set_k, set_v in incoming_env.items():
                                if os.environ.get(set_k) != set_v:
                                    os.environ[set_k] = set_v
                            caller_env_changed = True
                        last_caller_env = dict(incoming_env)

                    emit_progress: Any = None
                    if opts["stream_progress"]:
                        def _emit_rpc_prog(ev: dict[str, Any]) -> None:
                            with send_lock:
                                try:
                                    _send_msg(conn, {"stream": "progress", **ev})
                                except OSError:
                                    pass

                        emit_progress = _emit_rpc_prog
                    env_changed, env_overlay = _ENV_OVERLAY_MGR.apply_for_root(
                        root, opts["override_ini"], config_file=opts["config_file"]
                    )
                    if env_overlay.get("PYTEST_DISABLE_PLUGIN_AUTOLOAD"):
                        opts["disable_plugin_autoload"] = True
                    if env_changed or caller_env_changed:
                        if _harvest_bg_prewarm(install_if_match=False):
                            _abort_wedged_daemon(conn)
                        if not evicted:
                            evicted = _evict_all_first_party_modules(root)
                        plan_cache.clear()
                        _close_all_subinterp_pools()
                        _restart_sz_project()
                        pep734_incompatible_keys.clear()
                        manifest_gen += 1
                    cache_key = (
                        tuple(opts["targets"]),
                        opts["keyword"] or "",
                        opts["markexpr"] or "",
                        opts["workers"],
                        opts["enable_cov"],
                        opts["cov_branch"],
                        tuple(opts["cov_sources"]) if opts["enable_cov"] else (),
                        tuple(tuple(g) for g in opts["cov_paths"]) if opts["enable_cov"] else (),
                        opts["no_fast_asgi"],
                        tuple(opts["ignores"]),
                        tuple(opts["ignore_globs"]),
                        tuple(opts["deselect"]),
                        opts["basetemp"] or "",
                        opts["config_file"] or "",
                        opts["rootdir"] or "",
                        opts["disable_warnings"],
                        opts["import_mode"] or "",
                        bool(opts.get("no_src_path", False)),
                        opts["dist"] or "",
                        tuple(opts["plugins"]),
                        opts["disable_plugin_autoload"],
                        tuple(opts["override_ini"]),
                        tuple(opts["warnings_f"]),
                        opts["shard"],
                        opts["resolved_seed"],
                        opts["llm"],
                        opts["llm_full_tb"],
                        opts["expect_red"],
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
                        opts["emit_test_cases"],
                        opts["reruns"],
                        opts["reruns_delay"],
                        tuple(opts["only_rerun"]),
                        opts["snapshot_warn_unused"],
                        opts["snapshot_details"],
                        opts["maxfail"],
                        opts["lf_active"],
                        opts["ff_active"],
                        tuple(opts["lf_nodeids"]),
                        opts["has_async_tests"],
                        opts["uses_hypothesis"],
                        opts["capture_durations"],
                        opts["requested_backend"],
                        tuple(opts["extra_cli_args"]),
                        opts["replay_record"],
                        int(opts["async_io_concurrency"]),
                        tuple(opts["hermetic_async_files"]),
                        opts["cov_context"] or "",
                    )
                    # Check whether any non-`.py` data files read during prior collection changed.
                    cached_fork_plan = plan_cache.get(cache_key)
                    cached_sub_pool = subinterp_pools.get(cache_key)
                    data_dirty = (
                        (cached_fork_plan is not None and _collection_data_files_changed(cached_fork_plan.get("collection_data_files")))
                        or (cached_sub_pool is not None and _collection_data_files_changed(getattr(cached_sub_pool, "collection_data_files", None)))
                    )
                    if data_dirty:
                        if _harvest_bg_prewarm(install_if_match=False):
                            _abort_wedged_daemon(conn)
                        if not evicted:
                            evicted = _evict_all_first_party_modules(root)
                        plan_cache.clear()
                        _close_all_subinterp_pools()
                        manifest_gen += 1

                    # Join any background prewarm thread before checking thread count or forking.
                    p_gen, p_key, bg_pool, hung = _pop_bg_prewarm(cancel_if_running=False)
                    if hung:
                        _abort_wedged_daemon(conn)
                    prefer_cow_fork = _should_prefer_cow_fork(
                        opts["requested_backend"], _get_conftest_hooks()
                    )
                    use_pep734 = (
                        not prefer_cow_fork
                        and not daemon_pep734_cext_incompatible
                        and _should_attempt_pep734(opts["requested_backend"])
                        and cache_key not in pep734_incompatible_keys
                    )
                    _install_or_close_bg_pool(
                        p_gen, p_key, bg_pool, manifest_gen, cache_key, use_pep734
                    )

                    res: dict[str, Any] | None = None
                    plan_hit = False
                    fallback_reason: str | None = None

                    if use_pep734:
                        # SubInterpreterPlanPool is strictly single-use: never reuse an executed pool.
                        pool = subinterp_pools.pop(cache_key, None)
                        plan_hit = pool is not None
                        if pool is None:
                            _safe_emit(emit_progress, {"phase": "collecting"})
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
                                emit_test_cases=opts["emit_test_cases"],
                                reruns=opts["reruns"],
                                reruns_delay=opts["reruns_delay"],
                                only_rerun=opts["only_rerun"],
                                snapshot_warn_unused=opts["snapshot_warn_unused"],
                                snapshot_details=opts["snapshot_details"],
                                maxfail=opts["maxfail"],
                                lf_active=opts["lf_active"],
                                ff_active=opts["ff_active"],
                                lf_nodeids=opts["lf_nodeids"],
                                has_async_tests=opts["has_async_tests"],
                                capture_durations=opts["capture_durations"],
                                ignore_globs=opts["ignore_globs"],
                                deselect=opts["deselect"],
                                basetemp=opts["basetemp"],
                                config_file=opts["config_file"],
                                rootdir=opts["rootdir"],
                                disable_warnings=opts["disable_warnings"],
                                import_mode=opts["import_mode"],
                                dist=opts["dist"],
                                plugins=opts["plugins"],
                                disable_plugin_autoload=opts["disable_plugin_autoload"],
                                uses_hypothesis=opts["uses_hypothesis"],
                                enable_cov=opts["enable_cov"],
                                cov_branch=opts["cov_branch"],
                                cov_sources=opts["cov_sources"],
                                cov_paths=opts["cov_paths"],
                                no_fast_asgi=opts["no_fast_asgi"],
                                extra_cli_args=opts["extra_cli_args"],
                                replay_record=opts["replay_record"],
                                async_io_concurrency=opts["async_io_concurrency"],
                                hermetic_async_files=opts["hermetic_async_files"],
                                cov_context=opts["cov_context"],
                                no_src_path=opts["no_src_path"],
                            )
                            if col_err_resp is not None:
                                if "usage_error" in col_err_resp:
                                    res = {"ok": False, "usage_error": str(col_err_resp["usage_error"])}
                                else:
                                    if opts["llm"] and not opts["llm_full_tb"]:
                                        rr = os.path.realpath(str(root))
                                        for cf in col_err_resp.get("failures") or ():
                                            cf["longrepr"] = _format_llm_longrepr_text(str(cf.get("longrepr") or ""), rr)
                                    res = col_err_resp
                            elif pool is None:
                                pep734_incompatible_keys.add(cache_key)
                                fallback_reason = fb_err
                                if (fb_err and _is_pep734_cext_error(fb_err)) or bool(_DEAD_SUBINTERPRETERS):
                                    daemon_pep734_cext_incompatible = True

                        if res is None and pool is not None:
                            can_prewarm_standby = (
                                pool.can_reuse
                                and not opts["probes"]
                                and not opts["snapshot_update"]
                                and not opts["basetemp"]
                            )
                            res = pool.execute(
                                enable_cov=opts["enable_cov"],
                                finalize_and_close=True,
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
                                emit_test_cases=opts["emit_test_cases"],
                                reruns=opts["reruns"],
                                reruns_delay=opts["reruns_delay"],
                                only_rerun=opts["only_rerun"],
                                snapshot_warn_unused=opts["snapshot_warn_unused"],
                                snapshot_details=opts["snapshot_details"],
                                cov_sources=opts["cov_sources"],
                                cov_paths=opts["cov_paths"],
                                emit_progress=emit_progress,
                                plan_hit=plan_hit,
                                prev_lastfailed=opts["prev_lastfailed"],
                                expect_red=opts["expect_red"],
                                capture_durations=opts["capture_durations"],
                                durations_n=opts["durations_n"],
                                durations_min=opts["durations_min"],
                                cov_branch=opts["cov_branch"],
                                no_fast_asgi=opts["no_fast_asgi"],
                                subproc_zygote_cfg=opts["subproc_zygote_cfg"],
                                replay_record=opts["replay_record"],
                                subproc_zygote_mgr=opts["subproc_zygote_mgr"],
                                async_io_concurrency=opts["async_io_concurrency"],
                                hermetic_async_files=opts["hermetic_async_files"],
                                cov_context=opts["cov_context"],
                            )
                            if not res.get("timed_out") and can_prewarm_standby:
                                last_pep734_opts = dict(opts)
                                last_pep734_key = cache_key
                                bg_prewarm_after_send = (manifest_gen, cache_key, dict(opts))

                    if res is None:
                        last_pep734_opts = None
                        last_pep734_key = None
                        requested_backend = opts["requested_backend"]
                        use_spawn = _needs_spawn_backend(requested_backend)
                        mutating_snap = _is_mutating_inline_snapshot_mode(opts["inline_snapshot_mode"])
                        eff_dist_req = _resolve_effective_dist(
                            root,
                            opts["dist"],
                            override_ini=opts["override_ini"],
                            config_file=opts["config_file"],
                        )
                        eff_workers_req = 1 if eff_dist_req == "no" else opts["workers"]
                        if use_spawn:
                            if opts["enable_cov"] and not evicted:
                                evicted = _evict_all_first_party_modules(root)
                            _safe_emit(emit_progress, {"phase": "collecting"})
                            plan = _build_session_and_plan(
                                root=root,
                                targets=opts["targets"],
                                keyword=opts["keyword"],
                                markexpr=opts["markexpr"],
                                zero_assert_files=opts["zero_assert"],
                                n_workers=eff_workers_req,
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
                                emit_test_cases=opts["emit_test_cases"],
                                reruns=opts["reruns"],
                                reruns_delay=opts["reruns_delay"],
                                only_rerun=opts["only_rerun"],
                                snapshot_warn_unused=opts["snapshot_warn_unused"],
                                snapshot_details=opts["snapshot_details"],
                                maxfail=opts["maxfail"],
                                lf_active=opts["lf_active"],
                                ff_active=opts["ff_active"],
                                lf_nodeids=opts["lf_nodeids"],
                                has_async_tests=opts["has_async_tests"],
                                capture_durations=opts["capture_durations"],
                                ignore_globs=opts["ignore_globs"],
                                deselect=opts["deselect"],
                                basetemp=opts["basetemp"],
                                config_file=opts["config_file"],
                                rootdir=opts["rootdir"],
                                disable_warnings=opts["disable_warnings"],
                                import_mode=opts["import_mode"],
                                dist=opts["dist"],
                                plugins=opts["plugins"],
                                disable_plugin_autoload=opts["disable_plugin_autoload"],
                                uses_hypothesis=opts["uses_hypothesis"],
                                enable_cov=opts["enable_cov"],
                                cov_branch=opts["cov_branch"],
                                cov_sources=opts["cov_sources"],
                                cov_paths=opts["cov_paths"],
                                no_fast_asgi=opts["no_fast_asgi"],
                                extra_cli_args=opts["extra_cli_args"],
                                replay_record=opts["replay_record"],
                                async_io_concurrency=opts["async_io_concurrency"],
                                hermetic_async_files=opts["hermetic_async_files"],
                                cov_context=opts["cov_context"],
                            )
                            res = _execute_plan_spawned(
                                root,
                                plan,
                                opts,
                                backend_label=(
                                    "spawn (pep734-fallback)" if fallback_reason else "spawn"
                                ),
                                emit_progress=emit_progress,
                                plan_hit=False,
                            )
                        else:
                            backend_lbl = (
                                "cow-fork (pep734-fallback)"
                                if fallback_reason
                                else ("cow-fork (heki-isolated)" if requested_backend == "fork-heki" else "cow-fork")
                            )
                            plan = plan_cache.get(cache_key)
                            plan_hit = plan is not None
                            if plan is not None:
                                lpt_ctx = plan.get("_lpt_repartition_ctx")
                                if lpt_ctx is not None:
                                    cur_dur_mtime = _durations_file_mtime_ns(root)
                                    if cur_dur_mtime != plan.get("_durations_mtime_ns", 0):
                                        plan["units"], plan["_durations_mtime_ns"] = _partition_fine_lpt_units(
                                            root=root,
                                            **lpt_ctx,
                                        )
                            if plan is None:
                                if opts["enable_cov"] and not evicted:
                                    # Ensure first-party modules re-import so import-time coverage is recorded.
                                    evicted = _evict_all_first_party_modules(root)
                                _safe_emit(emit_progress, {"phase": "collecting"})
                                plan = _build_session_and_plan(
                                    root=root,
                                    targets=opts["targets"],
                                    keyword=opts["keyword"],
                                    markexpr=opts["markexpr"],
                                    zero_assert_files=opts["zero_assert"],
                                    n_workers=eff_workers_req,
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
                                    emit_test_cases=opts["emit_test_cases"],
                                    reruns=opts["reruns"],
                                    reruns_delay=opts["reruns_delay"],
                                    only_rerun=opts["only_rerun"],
                                    snapshot_warn_unused=opts["snapshot_warn_unused"],
                                    snapshot_details=opts["snapshot_details"],
                                    maxfail=opts["maxfail"],
                                    lf_active=opts["lf_active"],
                                    ff_active=opts["ff_active"],
                                    lf_nodeids=opts["lf_nodeids"],
                                    has_async_tests=opts["has_async_tests"],
                                    capture_durations=opts["capture_durations"],
                                    ignore_globs=opts["ignore_globs"],
                                    deselect=opts["deselect"],
                                    basetemp=opts["basetemp"],
                                    config_file=opts["config_file"],
                                    rootdir=opts["rootdir"],
                                    disable_warnings=opts["disable_warnings"],
                                    import_mode=opts["import_mode"],
                                    dist=opts["dist"],
                                    plugins=opts["plugins"],
                                    disable_plugin_autoload=opts["disable_plugin_autoload"],
                                    uses_hypothesis=opts["uses_hypothesis"],
                                    enable_cov=opts["enable_cov"],
                                    cov_branch=opts["cov_branch"],
                                    cov_sources=opts["cov_sources"],
                                    cov_paths=opts["cov_paths"],
                                    no_fast_asgi=opts["no_fast_asgi"],
                                    extra_cli_args=opts["extra_cli_args"],
                                    replay_record=opts["replay_record"],
                                    async_io_concurrency=opts["async_io_concurrency"],
                                    hermetic_async_files=opts["hermetic_async_files"],
                                    cov_context=opts["cov_context"],
                                    no_src_path=opts["no_src_path"],
                                )
                                if (
                                    not plan["collection_failed"]
                                    and not plan.get("runtestloop_handled")
                                    and not plan.get("has_custom_runtestloop")
                                    and not opts["probes"]
                                    and not opts["snapshot_update"]
                                    and not mutating_snap
                                    and not opts["basetemp"]
                                    and not _torch_cuda_initialized()
                                ):
                                    plan_cache[cache_key] = plan
                            if _torch_cuda_initialized():
                                plan_cache.pop(cache_key, None)
                                res = _execute_plan_spawned(
                                    root,
                                    plan,
                                    opts,
                                    backend_label="spawn",
                                    emit_progress=emit_progress,
                                    plan_hit=False,
                                )
                            else:
                                res = _execute_plan_forked(
                                    root,
                                    plan,
                                    eff_workers_req,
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
                                    emit_test_cases=opts["emit_test_cases"],
                                    cov_sources=opts["cov_sources"],
                                    cov_paths=opts["cov_paths"],
                                    emit_progress=emit_progress,
                                    plan_hit=plan_hit,
                                    prev_lastfailed=opts["prev_lastfailed"],
                                    expect_red=opts["expect_red"],
                                    capture_durations=opts["capture_durations"],
                                    durations_n=opts["durations_n"],
                                    durations_min=opts["durations_min"],
                                    cov_branch=opts["cov_branch"],
                                    no_fast_asgi=opts["no_fast_asgi"],
                                    subproc_zygote_cfg=opts["subproc_zygote_cfg"],
                                    replay_record=opts["replay_record"],
                                    subproc_zygote_mgr=opts["subproc_zygote_mgr"],
                                    async_io_concurrency=opts["async_io_concurrency"],
                                    hermetic_async_files=opts["hermetic_async_files"],
                                    cov_context=opts["cov_context"],
                                    prewarm_cexts=opts["prewarm_cexts"],
                                )
                        if fallback_reason:
                            res["fallback_reason"] = fallback_reason

                    if res.get("ok") is False and "usage_error" in res:
                        with send_lock:
                            _send_msg(conn, {"ok": False, "usage_error": str(res["usage_error"])})
                        last_idle_check = time.monotonic()
                        continue
                    force_exit = bool(res.pop("_force_daemon_exit", False))
                    if plan_hit:
                        res["collect_ms"] = 0.0
                    res["plan_cache_hit"] = plan_hit
                    res["evicted_modules_count"] = len(evicted)
                    res["elapsed_ms"] = round((time.perf_counter() - t0) * 1000.0, 2)
                    with send_lock:
                        _send_msg(conn, res)
                    if force_exit:
                        _close_sz_mgr()
                        try:
                            srv.close()
                        except Exception:
                            pass
                        _unlink_cleanup()
                        os._exit(0)
                    if bg_prewarm_after_send is not None:
                        _start_bg_prewarm(*bg_prewarm_after_send)
                    last_idle_check = time.monotonic()
                except Exception as exc:
                    if _is_pytest_usage_error(exc):
                        with send_lock:
                            _send_msg(conn, {"ok": False, "usage_error": str(exc)})
                    else:
                        with send_lock:
                            _send_msg(conn, {"ok": False, "error": f"{exc}\n{traceback.format_exc()}"})
            else:
                _send_msg(conn, {"ok": False, "error": f"unknown cmd: {cmd}"})


def serve_daemon(sock_path: str, root_dir: str) -> None:
    _raise_nofile_soft_limit()
    _sweep_dead_ryjin_tempdirs()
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
    _raise_nofile_soft_limit()
    _sweep_dead_ryjin_tempdirs()
    t_boot0 = time.perf_counter()
    root = Path(root_dir).resolve()
    token = os.environ.pop("RYJIN_RPC_TOKEN")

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
    _raise_nofile_soft_limit()
    _sweep_dead_ryjin_tempdirs()
    t0 = time.perf_counter()
    orig_stdout = sys.__stdout__ if sys.__stdout__ is not None else sys.stdout
    if os.name == "posix":
        try:
            _prog_fd = os.dup(1)
            os.set_inheritable(_prog_fd, False)
            orig_stdout = os.fdopen(_prog_fd, "w", encoding="utf-8", closefd=True)
        except OSError:
            pass
    root = Path(root_dir).resolve()
    resp_parent = Path(resp_path).parent
    if resp_parent.name.startswith("ryjin_cold_"):
        _HOST_CTX.cold_run_dir = str(resp_parent)
    _install_host_signal_handlers(daemon_idle_exit_zero=False)
    req = _read_cold_request_json()
    if os.name == "posix" and _USE_COLD_LIFELINE:
        try:
            lfd = os.dup(0)
            os.set_inheritable(lfd, False)
            _HOST_CTX.lifeline_fd = lfd
            devnull_fd = os.open(os.devnull, os.O_RDONLY)
            try:
                os.dup2(devnull_fd, 0)
            finally:
                os.close(devnull_fd)
        except OSError:
            pass
    cold_sz_mgr: Any = None
    try:
        opts = _extract_run_options(root, req)
        if os.name == "posix" and _USE_COLD_LIFELINE and _HOST_DIAG_FD >= 0:
            ao_toks_host = _read_active_addopts_tokens(
                root,
                override_ini=opts["override_ini"],
                config_file=opts["config_file"],
            )
            host_cli_toks = list(ao_toks_host) + list(opts["extra_cli_args"] or ())
            host_capture_off = (
                "-s" in host_cli_toks
                or "--capture=no" in host_cli_toks
                or "--capture=tee-sys" in host_cli_toks
                or any(
                    host_cli_toks[i] == "--capture"
                    and i + 1 < len(host_cli_toks)
                    and host_cli_toks[i + 1] in ("no", "tee-sys")
                    for i in range(len(host_cli_toks))
                )
            )
            if not host_capture_off:
                try:
                    devnull_w = os.open(os.devnull, os.O_WRONLY)
                    try:
                        os.dup2(devnull_w, 2)
                    finally:
                        os.close(devnull_w)
                except OSError:
                    pass
        cold_sz_mgr = _make_subproc_zygote_mgr(
            root,
            opts["no_subproc_zygote"],
            prewarm_cexts=opts["prewarm_cexts"],
        )
        _HOST_CTX.sz_mgr = cold_sz_mgr
        opts["subproc_zygote_mgr"] = cold_sz_mgr
        opts["subproc_zygote_cfg"] = (
            cold_sz_mgr.prepare_config(
                prewarm_cexts=opts["prewarm_cexts"],
                subproc_cov=opts["enable_cov"],
                cov_sources=opts["cov_sources"],
            )
            if cold_sz_mgr is not None
            else None
        )
        emit_progress: Any = None
        if opts["stream_progress"]:
            send_lock = threading.Lock()

            def _emit_cold_prog(ev: dict[str, Any]) -> None:
                line = json.dumps({"stream": "progress", **ev}, ensure_ascii=False) + "\n"
                with send_lock:
                    try:
                        orig_stdout.write(line)
                        orig_stdout.flush()
                    except OSError:
                        pass

            emit_progress = _emit_cold_prog
        _, cold_env_overlay = _ENV_OVERLAY_MGR.apply_for_root(
            root, opts["override_ini"], config_file=opts["config_file"]
        )
        if cold_env_overlay.get("PYTEST_DISABLE_PLUGIN_AUTOLOAD"):
            opts["disable_plugin_autoload"] = True
        res: dict[str, Any] | None = None
        fallback_reason: str | None = None
        eff_dist_cold = _resolve_effective_dist(
            root,
            opts["dist"],
            override_ini=opts["override_ini"],
            config_file=opts["config_file"],
        )
        eff_workers_req = 1 if eff_dist_cold == "no" else opts["workers"]

        prefer_cow_fork = _should_prefer_cow_fork(opts["requested_backend"])
        if not prefer_cow_fork and _should_attempt_pep734(opts["requested_backend"]):
            _safe_emit(emit_progress, {"phase": "collecting"})
            pool, col_err_resp, fb_err = SubInterpreterPlanPool.create_and_boot(
                root=root,
                targets=opts["targets"],
                keyword=opts["keyword"],
                markexpr=opts["markexpr"],
                zero_assert_files=opts["zero_assert"],
                n_workers=eff_workers_req,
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
                emit_test_cases=opts["emit_test_cases"],
                reruns=opts["reruns"],
                reruns_delay=opts["reruns_delay"],
                only_rerun=opts["only_rerun"],
                snapshot_warn_unused=opts["snapshot_warn_unused"],
                snapshot_details=opts["snapshot_details"],
                maxfail=opts["maxfail"],
                lf_active=opts["lf_active"],
                ff_active=opts["ff_active"],
                lf_nodeids=opts["lf_nodeids"],
                has_async_tests=opts["has_async_tests"],
                capture_durations=opts["capture_durations"],
                ignore_globs=opts["ignore_globs"],
                deselect=opts["deselect"],
                basetemp=opts["basetemp"],
                config_file=opts["config_file"],
                rootdir=opts["rootdir"],
                disable_warnings=opts["disable_warnings"],
                import_mode=opts["import_mode"],
                dist=opts["dist"],
                plugins=opts["plugins"],
                disable_plugin_autoload=opts["disable_plugin_autoload"],
                uses_hypothesis=opts["uses_hypothesis"],
                enable_cov=opts["enable_cov"],
                cov_branch=opts["cov_branch"],
                cov_sources=opts["cov_sources"],
                cov_paths=opts["cov_paths"],
                no_fast_asgi=opts["no_fast_asgi"],
                extra_cli_args=opts["extra_cli_args"],
                replay_record=opts["replay_record"],
                async_io_concurrency=opts["async_io_concurrency"],
                hermetic_async_files=opts["hermetic_async_files"],
                cov_context=opts["cov_context"],
                no_src_path=opts["no_src_path"],
            )
            if col_err_resp is not None:
                if "usage_error" in col_err_resp:
                    res = {"ok": False, "usage_error": str(col_err_resp["usage_error"])}
                else:
                    if opts["llm"] and not opts["llm_full_tb"]:
                        rr = os.path.realpath(str(root))
                        for cf in col_err_resp.get("failures") or ():
                            cf["longrepr"] = _format_llm_longrepr_text(str(cf.get("longrepr") or ""), rr)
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
                    emit_test_cases=opts["emit_test_cases"],
                    reruns=opts["reruns"],
                    reruns_delay=opts["reruns_delay"],
                    only_rerun=opts["only_rerun"],
                    snapshot_warn_unused=opts["snapshot_warn_unused"],
                    snapshot_details=opts["snapshot_details"],
                    cov_sources=opts["cov_sources"],
                    cov_paths=opts["cov_paths"],
                    emit_progress=emit_progress,
                    plan_hit=False,
                    prev_lastfailed=opts["prev_lastfailed"],
                    expect_red=opts["expect_red"],
                    capture_durations=opts["capture_durations"],
                    durations_n=opts["durations_n"],
                    durations_min=opts["durations_min"],
                    cov_branch=opts["cov_branch"],
                    no_fast_asgi=opts["no_fast_asgi"],
                    subproc_zygote_cfg=opts["subproc_zygote_cfg"],
                    replay_record=opts["replay_record"],
                    subproc_zygote_mgr=opts["subproc_zygote_mgr"],
                    async_io_concurrency=opts["async_io_concurrency"],
                    hermetic_async_files=opts["hermetic_async_files"],
                    cov_context=opts["cov_context"],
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
            _safe_emit(emit_progress, {"phase": "collecting"})
            plan = _build_session_and_plan(
                root=root,
                targets=opts["targets"],
                keyword=opts["keyword"],
                markexpr=opts["markexpr"],
                zero_assert_files=opts["zero_assert"],
                n_workers=eff_workers_req,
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
                emit_test_cases=opts["emit_test_cases"],
                reruns=opts["reruns"],
                reruns_delay=opts["reruns_delay"],
                only_rerun=opts["only_rerun"],
                snapshot_warn_unused=opts["snapshot_warn_unused"],
                snapshot_details=opts["snapshot_details"],
                maxfail=opts["maxfail"],
                lf_active=opts["lf_active"],
                ff_active=opts["ff_active"],
                lf_nodeids=opts["lf_nodeids"],
                has_async_tests=opts["has_async_tests"],
                capture_durations=opts["capture_durations"],
                ignore_globs=opts["ignore_globs"],
                deselect=opts["deselect"],
                basetemp=opts["basetemp"],
                config_file=opts["config_file"],
                rootdir=opts["rootdir"],
                disable_warnings=opts["disable_warnings"],
                import_mode=opts["import_mode"],
                dist=opts["dist"],
                plugins=opts["plugins"],
                disable_plugin_autoload=opts["disable_plugin_autoload"],
                uses_hypothesis=opts["uses_hypothesis"],
                enable_cov=opts["enable_cov"],
                cov_branch=opts["cov_branch"],
                cov_sources=opts["cov_sources"],
                cov_paths=opts["cov_paths"],
                no_fast_asgi=opts["no_fast_asgi"],
                extra_cli_args=opts["extra_cli_args"],
                replay_record=opts["replay_record"],
                async_io_concurrency=opts["async_io_concurrency"],
                hermetic_async_files=opts["hermetic_async_files"],
                cov_context=opts["cov_context"],
                no_src_path=opts["no_src_path"],
            )
            if use_spawn or _torch_cuda_initialized():
                res = _execute_plan_spawned(
                    root,
                    plan,
                    opts,
                    backend_label=(
                        "spawn (pep734-fallback)" if fallback_reason else "spawn"
                    ),
                    emit_progress=emit_progress,
                    plan_hit=False,
                )
            else:
                res = _execute_plan_forked(
                    root,
                    plan,
                    eff_workers_req,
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
                    emit_test_cases=opts["emit_test_cases"],
                    cov_sources=opts["cov_sources"],
                    cov_paths=opts["cov_paths"],
                    emit_progress=emit_progress,
                    plan_hit=False,
                    prev_lastfailed=opts["prev_lastfailed"],
                    expect_red=opts["expect_red"],
                    capture_durations=opts["capture_durations"],
                    durations_n=opts["durations_n"],
                    durations_min=opts["durations_min"],
                    cov_branch=opts["cov_branch"],
                    no_fast_asgi=opts["no_fast_asgi"],
                    subproc_zygote_cfg=opts["subproc_zygote_cfg"],
                    replay_record=opts["replay_record"],
                    subproc_zygote_mgr=opts["subproc_zygote_mgr"],
                    async_io_concurrency=opts["async_io_concurrency"],
                    hermetic_async_files=opts["hermetic_async_files"],
                    cov_context=opts["cov_context"],
                    prewarm_cexts=opts["prewarm_cexts"],
                )
            if fallback_reason:
                res["fallback_reason"] = fallback_reason

        if not (res.get("ok") is False and "usage_error" in res):
            res.pop("_force_daemon_exit", None)
            res["plan_cache_hit"] = False
            res["elapsed_ms"] = round((time.perf_counter() - t0) * 1000.0, 2)
    except KeyboardInterrupt:
        raise
    except BaseException as exc:
        if _is_pytest_usage_error(exc):
            res = {"ok": False, "usage_error": str(exc)}
        else:
            res = {
                "ok": False,
                "error": _scrub_secrets_in_text(
                    f"{exc}\n{traceback.format_exc()}",
                    _collect_exc_secret_values(exc, os.path.realpath(str(root))),
                ),
            }
    finally:
        if cold_sz_mgr is not None:
            if _HOST_CTX.sz_mgr is cold_sz_mgr:
                _HOST_CTX.sz_mgr = None
            try:
                cold_sz_mgr.close()
            except Exception:
                pass
    Path(resp_path).write_text(json.dumps(res, ensure_ascii=False))
    try:
        orig_stdout.flush()
    except Exception:
        pass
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
                maxfail=opts["maxfail"],
                lf_active=opts["lf_active"],
                ff_active=opts["ff_active"],
                lf_nodeids=opts["lf_nodeids"],
                ignore_globs=opts["ignore_globs"],
                deselect=opts["deselect"],
                basetemp=opts["basetemp"],
                config_file=opts["config_file"],
                rootdir=opts["rootdir"],
                disable_warnings=opts["disable_warnings"],
                import_mode=opts["import_mode"],
                dist=opts["dist"],
                plugins=opts["plugins"],
                disable_plugin_autoload=opts["disable_plugin_autoload"],
                uses_hypothesis=opts["uses_hypothesis"],
                extra_cli_args=opts["extra_cli_args"],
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
                cov_sources=opts["cov_sources"],
                cov_paths=opts["cov_paths"],
                prev_lastfailed=opts["prev_lastfailed"],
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
