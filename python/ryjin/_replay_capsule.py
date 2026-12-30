"""Opt-in hermetic per-file test capsule recorder for `--replay-cache`.

Records executed `(rel_path, qualname)` symbols, touched modules, non-Python
data reads, directory listings, stat/existence probes, first-party `@lru_cache`
hit dependencies, hermeticity status with concrete reasons, and exact
line/branch coverage slices without adding an extra `sys.monitoring` tool ID.
"""

from __future__ import annotations

import ast
import builtins
import dis
import functools
import hashlib
import importlib.machinery
import io
import os
import shutil
import stat
import subprocess
import sys
import threading
import types
import urllib.parse
import warnings
import weakref
from collections.abc import Sequence
from typing import Any, Callable

try:
    import fcntl as _fcntl
except ImportError:
    _fcntl = None  # type: ignore[assignment]

try:
    import blake3 as _blake3  # type: ignore[import-not-found]
except Exception:
    _blake3 = None

_ORIG_BUILTIN_OPEN = builtins.open
_ORIG_IO_OPEN = io.open
_ORIG_OS_OPEN = os.open
_ORIG_OS_SCANDIR = os.scandir
_ORIG_OS_LISTDIR = os.listdir
_ORIG_OS_STAT = os.stat
_ORIG_OS_LSTAT = os.lstat
_ORIG_OS_ACCESS = os.access
_ORIG_OSP_EXISTS = os.path.exists
_ORIG_OSP_LEXISTS = os.path.lexists
_ORIG_OSP_ISFILE = os.path.isfile
_ORIG_OSP_ISDIR = os.path.isdir
_ORIG_OSP_ISLINK = os.path.islink
_ORIG_FUNCTOOLS_LRU_CACHE = functools.lru_cache
_ORIG_FUNCTOOLS_CACHE = functools.cache
_ORIG_FUNCTOOLS_CACHED_PROPERTY = functools.cached_property
_WRITE_FLAGS = os.O_WRONLY | os.O_RDWR | os.O_CREAT | os.O_TRUNC | os.O_APPEND


def _orig_isfile(path: str) -> bool:
    try:
        return stat.S_ISREG(_ORIG_OS_STAT(path).st_mode)
    except OSError:
        return False


def _orig_lexists(path: str) -> bool:
    try:
        _ORIG_OS_LSTAT(path)
        return True
    except OSError:
        return False


def _orig_islink(path: str) -> bool:
    try:
        return stat.S_ISLNK(_ORIG_OS_LSTAT(path).st_mode)
    except OSError:
        return False
_PROCESS_SPAWN_EVENTS = frozenset({
    "_posixsubprocess.fork_exec",
    "os.fork",
    "os.posix_spawn",
    "os.posix_spawnp",
    "os.spawn",
    "winapi.CreateProcess",
})
_MATCH_WORKSPACE_REL_CACHE: dict[tuple[str, int], str | None] = {}
_SHARED_FIXTURE_DEPS: dict[int, Any] = {}
_MODULE_IMPORT_DEPS: dict[str, Any] = {}
_WORKER_SYMBOL_IO: dict[tuple[Any, ...], dict[str, Any]] = {}
_WORKER_STATEFUL_QNS: set[tuple[str, str]] = set()
_WORKER_RECV_FINALIZERS: dict[tuple[Any, ...], weakref.finalize] = {}
_CODE_REPLAY_META: dict[tuple[int, int, str], tuple[str, int]] = {}
_STATEFUL_OPNAMES = frozenset({"STORE_ATTR", "STORE_SUBSCR", "STORE_GLOBAL"})
_EXEC_MODULE_HOOK_INSTALLED: list[bool] = [False]
_EXISTENCE_PROBE_FUNCS = frozenset({
    "exists",
    "lexists",
    "isfile",
    "isdir",
    "islink",
    "is_dir",
    "is_file",
    "is_symlink",
    "is_mount",
    "is_junction",
    "is_block_device",
    "is_char_device",
    "is_fifo",
    "is_socket",
})


def _is_existence_stat_caller() -> bool:
    try:
        fr: Any = sys._getframe(3)
    except ValueError:
        return False
    for _ in range(3):
        if fr is None:
            break
        fn = fr.f_code.co_filename or ""
        if _match_workspace_rel(fn) is not None:
            break
        is_path_mod = (
            fn.startswith("<frozen ")
            and any(m in fn for m in ("genericpath", "posixpath", "ntpath"))
        ) or fn.endswith((
            "/genericpath.py",
            "\\genericpath.py",
            "/posixpath.py",
            "\\posixpath.py",
            "/ntpath.py",
            "\\ntpath.py",
        ))
        is_pathlib = (
            fn.endswith(("/pathlib.py", "\\pathlib.py"))
            or "/pathlib/" in fn
            or "\\pathlib\\" in fn
        )
        if not is_path_mod and not is_pathlib:
            break
        if (fr.f_code.co_name or "") in _EXISTENCE_PROBE_FUNCS:
            return True
        fr = fr.f_back
    return False

_DIR_LISTING_SKIP_NAMES = frozenset({
    ".git",
    "__pycache__",
    ".ryjin_cache",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
})
_INTERNAL_IGNORED_ENV_KEYS = frozenset({
    "_",
    "SHLVL",
    "PWD",
    "OLDPWD",
    "RYJIN_RPC_TOKEN",
    "COVERAGE_FILE",
    "PYTEST_CURRENT_TEST",
    "RYJIN_TEST_PYTHON",
    "RYJIN_REPLAY_EXPLAIN_ALL",
    "PYTEST_XDIST_WORKER",
    "PYTEST_XDIST_WORKER_COUNT",
    "PYTEST_XDIST_TESTRUNUID",
})

_SKIP_DIR_NAMES = frozenset({
    ".git",
    ".venv",
    "venv",
    "env",
    "node_modules",
    "__pycache__",
    ".ryjin_cache",
    ".pytest_cache",
    "target",
    "build",
    "dist",
    ".tox",
    ".nox",
    ".mypy_cache",
    ".ruff_cache",
    ".eggs",
    "site-packages",
})
_IMPORTLIB_MODS = frozenset({
    "_frozen_importlib",
    "_frozen_importlib_external",
    "importlib._bootstrap",
    "importlib._bootstrap_external",
    "_pytest.assertion.rewrite",
    "linecache",
})
_THIS_FILE_REAL = os.path.normcase(os.path.realpath(__file__)) if os.name == "nt" else os.path.realpath(__file__)

_REPLAY_TLS = threading.local()
_ACTIVE_FS_SINK: list[Any] = [None]
_AUDIT_HOOK_INSTALLED: list[bool] = [False]
_LRU_HOOK_STATE: dict[str, Any] = {"installed": False, "roots": []}


def _in_hook() -> bool:
    return bool(getattr(_REPLAY_TLS, "in_hook", False))


def _get_lru_stack() -> list[_LruMissFrame]:
    stack = getattr(_REPLAY_TLS, "lru_stack", None)
    if stack is None:
        stack = []
        _REPLAY_TLS.lru_stack = stack
    return stack


def _strip_win_verbatim(path_str: str) -> str:
    if os.name == "nt":
        if path_str.startswith("\\\\?\\UNC\\"):
            return "\\\\" + path_str[8:]
        if path_str.startswith("\\\\?\\"):
            return path_str[4:]
    return path_str


def _resolve_real_with_tail(path_str: str) -> str:
    prev = _in_hook()
    _REPLAY_TLS.in_hook = True
    try:
        cur = os.path.abspath(path_str)
        tail: list[str] = []
        while True:
            if _orig_lexists(cur):
                real = _strip_win_verbatim(os.path.realpath(cur))
                if tail:
                    return os.path.normpath(os.path.join(real, *reversed(tail)))
                return real
            parent, name = os.path.split(cur)
            if not name or parent == cur:
                return _strip_win_verbatim(os.path.realpath(path_str))
            tail.append(name)
            cur = parent
    finally:
        _REPLAY_TLS.in_hook = prev


def _path_cmp_key(path_str: str) -> str:
    return os.path.normcase(path_str) if os.name == "nt" else path_str


def _resolve_dir_fd_path(dir_fd: Any) -> str | None:
    if not isinstance(dir_fd, int) or isinstance(dir_fd, bool) or dir_fd < 0:
        return None
    try:
        if sys.platform.startswith("linux"):
            resolved = os.readlink(f"/proc/self/fd/{dir_fd}")
            return resolved if os.path.isabs(resolved) else None
        if sys.platform == "darwin" and _fcntl is not None and hasattr(_fcntl, "F_GETPATH"):
            raw = _fcntl.fcntl(dir_fd, _fcntl.F_GETPATH, b"\0" * 1024)
            resolved = os.fsdecode(bytes(raw).split(b"\0", 1)[0])
            return resolved if os.path.isabs(resolved) else None
    except (OSError, ValueError, AttributeError):
        return None
    return None


def _hash_bytes(data: bytes) -> str:
    b3 = _blake3
    if b3 is not None and sys.modules.get("blake3", b3) is not None:
        try:
            return f"blake3:{b3.blake3(data).hexdigest()}"
        except Exception:
            pass
    return f"blake2b:{hashlib.blake2b(data, digest_size=32).hexdigest()}"


def _should_skip_dir_entry(name: str) -> bool:
    return (
        name in _DIR_LISTING_SKIP_NAMES
        or name.startswith(".coverage")
        or name.endswith((".pyc", ".pyo", ".pyd", ".ryjin_tmp"))
    )


def compute_dir_listing_hash(dir_path: str) -> str:
    """Compute a canonical BLAKE2b-256 digest matching `replay_partial.rs::compute_dir_listing_hash`."""
    prev = _in_hook()
    _REPLAY_TLS.in_hook = True
    try:
        entries: list[tuple[bytes, bytes]] = []
        with _ORIG_OS_SCANDIR(dir_path) as it:
            for entry in it:
                name = entry.name
                if _should_skip_dir_entry(name):
                    continue
                try:
                    if entry.is_symlink():
                        kind = b"L"
                    elif entry.is_dir(follow_symlinks=False):
                        kind = b"D"
                    elif entry.is_file(follow_symlinks=False):
                        kind = b"F"
                    else:
                        kind = b"O"
                except OSError:
                    continue
                if os.name == "nt":
                    try:
                        name_bytes = name.encode("utf-8", "surrogatepass")
                    except UnicodeEncodeError:
                        name_bytes = name.encode("utf-8", "replace")
                else:
                    name_bytes = os.fsencode(name)
                entries.append((name_bytes, kind))
        entries.sort()
        h = hashlib.blake2b(digest_size=32)
        for name_bytes, kind in entries:
            h.update(kind)
            h.update(b":")
            h.update(name_bytes)
            h.update(b"\n")
        return f"dir_b2:{h.hexdigest()}"
    except OSError:
        return "missing"
    finally:
        _REPLAY_TLS.in_hook = prev


def _caller_is_importlib(depth: int = 2) -> bool:
    try:
        fr = sys._getframe(depth)
    except ValueError:
        return False
    mod_name = fr.f_globals.get("__name__", "")
    if mod_name in _IMPORTLIB_MODS:
        return True
    fname = fr.f_code.co_filename
    return (
        fname.endswith(("zygote_host.py", "/zygote_host.py", "\\zygote_host.py"))
        and mod_name in ("__main__", "zygote_host")
    )


def _is_internal_runner_call(start_depth: int = 2) -> bool:
    """Return True when the nearest non-stdlib caller belongs to pytest, pluggy, importlib, or ryjin."""
    prev = _in_hook()
    _REPLAY_TLS.in_hook = True
    try:
        try:
            fr: Any = sys._getframe(start_depth)
        except ValueError:
            return False
        sink = _ACTIVE_FS_SINK[0]
        rc_cache: dict[tuple[str, str], int] | None = (
            getattr(sink, "_runner_call_cache", None) if sink is not None else None
        )
        this_cmp = _path_cmp_key(_THIS_FILE_REAL)
        depth = 0
        while fr is not None and depth < 64:
            fname = fr.f_code.co_filename or ""
            if fname == __file__:
                fr = fr.f_back
                depth += 1
                continue
            mod_name = str(fr.f_globals.get("__name__", "") or "")
            if mod_name in _IMPORTLIB_MODS:
                return True
            if mod_name in ("_pytest", "pluggy", "pytest") or mod_name.startswith(
                ("_pytest.", "pluggy.", "pytest.")
            ):
                return True
            if rc_cache is not None:
                ck = (fname, mod_name)
                cached = rc_cache.get(ck)
                if cached is not None:
                    if cached == 1:
                        return True
                    if cached == 2:
                        return False
                    fr = fr.f_back
                    depth += 1
                    continue
            verdict = 0
            if fname and not fname.startswith("<") and _path_cmp_key(_resolve_real_with_tail(fname)) == this_cmp:
                verdict = 0
            elif (
                fname.endswith(("zygote_host.py", "/zygote_host.py", "\\zygote_host.py"))
                and mod_name in ("__main__", "zygote_host")
            ):
                verdict = 1
            elif "site-packages" in fname or "dist-packages" in fname:
                verdict = 2
            elif fname and not fname.startswith("<"):
                if sink is not None and hasattr(sink, "_rel_if_workspace"):
                    pair = sink._rel_if_workspace(fname)
                    if pair is not None:
                        _real, rel = pair
                        if (
                            rel != "."
                            and rel.endswith(".py")
                            and not sink._is_cache_or_pycache(rel)
                            and not sink._is_inside_venv_or_pkg_metadata(rel)
                        ):
                            verdict = 2
                elif _match_workspace_rel(fname) is not None:
                    verdict = 2
            if rc_cache is not None:
                rc_cache[(fname, mod_name)] = verdict
            if verdict == 1:
                return True
            if verdict == 2:
                return False
            fr = fr.f_back
            depth += 1
        return False
    finally:
        _REPLAY_TLS.in_hook = prev


def _sqlite_uri_to_path(raw_str: str) -> str | None:
    if not raw_str or raw_str == ":memory:":
        return None
    if not raw_str.startswith("file:"):
        return raw_str
    parsed = urllib.parse.urlparse(raw_str)
    if "mode=memory" in parsed.query.split("&"):
        return None
    db_path = urllib.parse.unquote(parsed.path or "")
    if not db_path:
        return None
    if os.name == "nt" and len(db_path) >= 3 and db_path[0] == "/" and db_path[2] == ":":
        db_path = db_path[1:]
    return db_path


_SAFE_SIG_CO_ATTRS = frozenset({
    "co_names",
    "co_freevars",
    "co_cellvars",
    "co_varnames",
    "co_argcount",
    "co_posonlyargcount",
    "co_kwonlyargcount",
    "co_nlocals",
    "co_flags",
    "co_name",
    "co_qualname",
})
_CODE_READER_CLASS_CACHE: dict[tuple[str, int, str, bytes, bool], str] = {}


def _code_only_reads_safe_sig_attrs(code: types.CodeType) -> bool:
    if "repr" in code.co_names:
        return False
    if any(
        c == "__code__" or (isinstance(c, (tuple, frozenset)) and "__code__" in c)
        for c in code.co_consts
    ):
        return False
    try:
        ins_list = list(dis.get_instructions(code))
        saw_code_load = False
        code_vars: set[str] = set()
        for i, ins in enumerate(ins_list):
            if ins.opname == "LOAD_ATTR" and ins.argval == "__code__":
                saw_code_load = True
                nxt = ins_list[i + 1] if i + 1 < len(ins_list) else None
                if nxt is None:
                    return False
                if nxt.opname == "LOAD_ATTR" and nxt.argval in _SAFE_SIG_CO_ATTRS:
                    continue
                if nxt.opname == "STORE_FAST" and isinstance(nxt.argval, str):
                    code_vars.add(nxt.argval)
                    continue
                return False
        if not saw_code_load:
            return False
        if code_vars:
            if any(v in code.co_cellvars or v in code.co_freevars for v in code_vars):
                return False
            for j, op in enumerate(ins_list):
                av = op.argval
                if isinstance(av, str) and av in code_vars:
                    if op.opname in ("STORE_FAST", "DELETE_FAST"):
                        continue
                    if op.opname in (
                        "LOAD_FAST",
                        "LOAD_FAST_CHECK",
                        "LOAD_FAST_BORROW",
                        "LOAD_FAST_AND_CLEAR",
                    ):
                        nxt = ins_list[j + 1] if j + 1 < len(ins_list) else None
                        if (
                            nxt is not None
                            and nxt.opname == "LOAD_ATTR"
                            and nxt.argval in _SAFE_SIG_CO_ATTRS
                        ):
                            continue
                    return False
                if isinstance(av, tuple) and any(v in code_vars for v in av):
                    if (
                        op.opname == "STORE_FAST_LOAD_FAST"
                        and len(av) == 2
                        and av[0] in code_vars
                    ):
                        if av[1] not in code_vars:
                            continue
                        nxt = ins_list[j + 1] if j + 1 < len(ins_list) else None
                        if (
                            nxt is not None
                            and nxt.opname == "LOAD_ATTR"
                            and nxt.argval in _SAFE_SIG_CO_ATTRS
                        ):
                            continue
                    return False
        return True
    except Exception:
        return False


def _classify_code_attr_reader() -> str | None:
    try:
        fr: Any = sys._getframe(2)
    except ValueError:
        return "full"
    fname = fr.f_code.co_filename or ""
    if fname.endswith(("_replay_capsule.py", "zygote_host.py")):
        return None
    rel = _match_workspace_rel(fname)
    is_ext = rel is None or "site-packages" in rel or rel.startswith((".venv/", "venv/"))
    if is_ext and str(fr.f_globals.get("__name__", "") or "") == "dis":
        return "full"
    code = fr.f_code
    ckey = (code.co_filename, code.co_firstlineno, code.co_name, code.co_code, is_ext)
    cached = _CODE_READER_CLASS_CACHE.get(ckey)
    if cached is not None:
        return cached
    mode = ("extsig" if is_ext else "sig") if _code_only_reads_safe_sig_attrs(code) else "full"
    if len(_CODE_READER_CLASS_CACHE) > 2048:
        _CODE_READER_CLASS_CACHE.clear()
    _CODE_READER_CLASS_CACHE[ckey] = mode
    return mode


def _note_line_read(filename: Any, *, skip_caller_check: bool = False) -> None:
    if not filename or _in_hook():
        return
    sink = _ACTIVE_FS_SINK[0]
    if sink is None or not hasattr(sink, "note_line"):
        return
    if not skip_caller_check:
        try:
            fr: Any = sys._getframe(2)
        except ValueError:
            fr = None
        while fr is not None and (fr.f_code.co_filename or "").endswith("_replay_capsule.py"):
            fr = fr.f_back
        if fr is not None:
            cf = fr.f_code.co_filename or ""
            mn = str(fr.f_globals.get("__name__", "") or "")
            if mn == "_pytest" or mn.startswith("_pytest.") or cf.endswith("zygote_host.py"):
                return
    _REPLAY_TLS.in_hook = True
    try:
        fn_str = os.fsdecode(filename) if isinstance(filename, (str, bytes, os.PathLike)) else str(filename)
        is_ws, _is_cf, rel = sink._classify_owner_file(fn_str)
        if is_ws and rel is not None and rel.endswith(".py"):
            sink.note_line(rel, "*")
    except Exception:
        pass
    finally:
        _REPLAY_TLS.in_hook = False


def _install_line_reader_hooks(saved: dict[str, Any]) -> None:
    import logging

    prop_saved: list[tuple[type[Any], bool, Any]] = []
    ga_saved: list[tuple[type[Any], bool, Any]] = []
    for cls, attr in ((warnings.WarningMessage, "filename"), (logging.LogRecord, "pathname")):
        had_orig = "lineno" in cls.__dict__
        orig_desc = cls.__dict__.get("lineno")
        prop_saved.append((cls, had_orig, orig_desc))
        had_orig_ga = "__getattribute__" in cls.__dict__
        orig_ga = cls.__getattribute__
        ga_saved.append((cls, had_orig_ga, orig_ga))

        def _make_prop(_attr: str = attr, _orig_ga: Any = orig_ga) -> property:
            def _get(self: Any) -> Any:
                d = _orig_ga(self, "__dict__")
                _note_line_read(d.get(_attr))
                try:
                    return d["lineno"]
                except KeyError:
                    raise AttributeError("lineno") from None

            def _put(self: Any, value: Any) -> None:
                _orig_ga(self, "__dict__")["lineno"] = value

            return property(_get, _put)

        def _make_ga(_orig_ga: Any = orig_ga, _attr: str = attr) -> Any:
            def _ga(self: Any, name: str) -> Any:
                val = _orig_ga(self, name)
                if name == "__dict__":
                    try:
                        fr: Any = sys._getframe(1)
                    except ValueError:
                        fr = None
                    if fr is not None:
                        cf = fr.f_code.co_filename or ""
                        mn = str(fr.f_globals.get("__name__", "") or "")
                        if (
                            not cf.endswith(("zygote_host.py", "_replay_capsule.py"))
                            and mn not in ("logging", "warnings", "_pytest")
                            and not mn.startswith(("logging.", "_pytest."))
                        ):
                            _note_line_read(val.get(_attr), skip_caller_check=True)
                return val

            return _ga

        cls.lineno = _make_prop(attr, orig_ga)  # type: ignore[attr-defined]
        cls.__getattribute__ = _make_ga(orig_ga, attr)  # type: ignore[method-assign]
    saved["line_props"] = prop_saved
    saved["line_getattrs"] = ga_saved

    orig_fmt = logging.Formatter.format
    saved["logging_fmt"] = orig_fmt

    def _wrapped_fmt(self: Any, record: Any) -> str:
        style = getattr(self, "_style", None)
        fmt_str = f"{getattr(self, '_fmt', '')}{getattr(style, '_fmt', '')}"
        if (
            "lineno" in fmt_str
            and not type(self).__module__.startswith("_pytest")
            and not type(style).__module__.startswith("_pytest")
        ):
            _note_line_read(getattr(record, "pathname", None))
        return orig_fmt(self, record)

    logging.Formatter.format = _wrapped_fmt  # type: ignore[method-assign]

    orig_warn_fmt = warnings.formatwarning
    saved["warnings_fmt"] = orig_warn_fmt

    def _wrapped_warn_fmt(
        message: Any,
        category: Any,
        filename: str,
        lineno: int,
        line: str | None = None,
    ) -> str:
        _note_line_read(filename)
        return orig_warn_fmt(message, category, filename, lineno, line)

    warnings.formatwarning = _wrapped_warn_fmt

    pt_log = sys.modules.get("_pytest.logging")
    if pt_log is None:
        try:
            import _pytest.logging as pt_log  # type: ignore[import-not-found]
        except Exception:
            pt_log = None
    cap_cls = getattr(pt_log, "LogCaptureFixture", None) if pt_log is not None else None
    if cap_cls is not None and isinstance(cap_cls.__dict__.get("text"), property):
        orig_text_prop = cap_cls.__dict__["text"]
        orig_fget = orig_text_prop.fget
        if orig_fget is not None:
            saved["caplog_text_prop"] = (cap_cls, orig_text_prop)

            def _wrapped_caplog_text(self: Any) -> str:
                try:
                    for rec in getattr(self, "records", ()):
                        _note_line_read(getattr(rec, "pathname", None), skip_caller_check=True)
                except Exception:
                    pass
                return orig_fget(self)

            cap_cls.text = property(_wrapped_caplog_text, orig_text_prop.fset, orig_text_prop.fdel, orig_text_prop.__doc__)


def _restore_line_reader_hooks(saved: dict[str, Any]) -> None:
    import logging

    for cls, had_orig, orig_desc in saved.get("line_props") or ():
        if had_orig:
            cls.lineno = orig_desc  # type: ignore[attr-defined]
        elif "lineno" in cls.__dict__:
            delattr(cls, "lineno")
    for cls, had_orig_ga, orig_ga in saved.get("line_getattrs") or ():
        if had_orig_ga:
            cls.__getattribute__ = orig_ga  # type: ignore[method-assign]
        elif "__getattribute__" in cls.__dict__:
            delattr(cls, "__getattribute__")
    if "logging_fmt" in saved:
        logging.Formatter.format = saved["logging_fmt"]  # type: ignore[method-assign]
    if "warnings_fmt" in saved:
        warnings.formatwarning = saved["warnings_fmt"]
    if "caplog_text_prop" in saved:
        cap_cls, orig_text_prop = saved["caplog_text_prop"]
        cap_cls.text = orig_text_prop


def _ensure_audit_hook() -> None:
    if _AUDIT_HOOK_INSTALLED[0]:
        return

    def _ryjin_audit_hook(event: str, args: tuple[Any, ...]) -> None:
        sink = _ACTIVE_FS_SINK[0]
        if sink is None or _in_hook():
            return
        if event in _PROCESS_SPAWN_EVENTS:
            if getattr(_REPLAY_TLS, "in_allowed_popen", False):
                return
            if _is_internal_runner_call(2):
                return
            _REPLAY_TLS.in_hook = True
            try:
                if hasattr(sink, "on_process_spawn"):
                    sink.on_process_spawn(event)
            finally:
                _REPLAY_TLS.in_hook = False
            return
        if event == "object.__getattr__":
            if len(args) >= 2 and args[1] == "__code__":
                on_code_attr = getattr(sink, "on_code_attr_read", None)
                if on_code_attr is not None:
                    _REPLAY_TLS.in_hook = True
                    try:
                        mode = _classify_code_attr_reader()
                        if mode is not None:
                            on_code_attr(args[0], mode)
                    finally:
                        _REPLAY_TLS.in_hook = False
            return
        if event not in ("open", "os.scandir", "os.listdir", "sqlite3.connect"):
            return
        if _caller_is_importlib(2):
            return
        _REPLAY_TLS.in_hook = True
        try:
            if event == "sqlite3.connect" and len(args) >= 1:
                raw_db = args[0]
                if not isinstance(raw_db, (str, bytes, os.PathLike)):
                    return
                try:
                    raw_str = os.fsdecode(raw_db)
                except Exception:
                    return
                db_path = _sqlite_uri_to_path(raw_str)
                if not db_path:
                    return
                sink.on_open(db_path, "r", from_audit=True)
                for suffix in ("-wal", "-shm"):
                    side = db_path + suffix
                    if _orig_isfile(side):
                        sink.on_open(side, "r", from_audit=True)
            elif event == "open" and len(args) >= 3:
                path_arg, mode_arg, flags_arg = args[0], args[1], args[2]
                if isinstance(path_arg, int):
                    return
                if isinstance(mode_arg, str) and mode_arg:
                    eff_mode = mode_arg
                elif isinstance(flags_arg, int) and (flags_arg & _WRITE_FLAGS):
                    eff_mode = "w"
                else:
                    eff_mode = "r"
                sink.on_open(path_arg, eff_mode, from_audit=True)
            elif event in ("os.scandir", "os.listdir") and len(args) >= 1:
                path_arg = args[0]
                if isinstance(path_arg, int):
                    base = _resolve_dir_fd_path(path_arg)
                    if base is not None:
                        sink.on_dir_read(base, from_audit=True)
                    else:
                        sink.on_unresolvable_dir_fd()
                    return
                sink.on_dir_read(os.getcwd() if path_arg is None else path_arg, from_audit=True)
        finally:
            _REPLAY_TLS.in_hook = False

    sys.addaudithook(_ryjin_audit_hook)
    _AUDIT_HOOK_INSTALLED[0] = True


def _install_fs_hooks(sink: Any) -> dict[str, Any]:
    _ensure_audit_hook()
    saved = {
        "prev_sink": _ACTIVE_FS_SINK[0],
        "bo": builtins.open,
        "io": io.open,
        "os_open": os.open,
        "scandir": os.scandir,
        "listdir": os.listdir,
        "stat": os.stat,
        "lstat": os.lstat,
        "os_access": os.access,
    }
    orig_bo = saved["bo"]
    orig_io = saved["io"]
    orig_os_open = saved["os_open"]
    orig_scandir = saved["scandir"]
    orig_listdir = saved["listdir"]
    orig_stat = saved["stat"]
    orig_lstat = saved["lstat"]
    orig_access = saved["os_access"]

    def _wrap_bo(file: Any, mode: str = "r", *args: Any, **kwargs: Any) -> Any:
        if _in_hook():
            return orig_bo(file, mode, *args, **kwargs)
        _REPLAY_TLS.in_hook = True
        try:
            if not _caller_is_importlib(2):
                sink.on_open(file, mode, from_audit=False)
            return orig_bo(file, mode, *args, **kwargs)
        finally:
            _REPLAY_TLS.in_hook = False

    def _wrap_io(file: Any, mode: str = "r", *args: Any, **kwargs: Any) -> Any:
        if _in_hook():
            return orig_io(file, mode, *args, **kwargs)
        _REPLAY_TLS.in_hook = True
        try:
            if not _caller_is_importlib(2):
                sink.on_open(file, mode, from_audit=False)
            return orig_io(file, mode, *args, **kwargs)
        finally:
            _REPLAY_TLS.in_hook = False

    def _wrap_os_open(path: Any, flags: int, *args: Any, **kwargs: Any) -> int:
        if _in_hook():
            return orig_os_open(path, flags, *args, **kwargs)
        _REPLAY_TLS.in_hook = True
        try:
            if not _caller_is_importlib(2):
                mode_str = "w" if (flags & _WRITE_FLAGS) else "r"
                dir_fd = kwargs.get("dir_fd")
                if dir_fd is not None:
                    try:
                        raw_p = os.fsdecode(path)
                    except Exception:
                        raw_p = ""
                    if not raw_p:
                        sink.on_unresolvable_dir_fd()
                    elif os.path.isabs(raw_p):
                        sink.on_open(path, mode_str, from_audit=False)
                    else:
                        base_dir = _resolve_dir_fd_path(dir_fd)
                        if base_dir is not None:
                            sink.on_open(os.path.join(base_dir, raw_p), mode_str, from_audit=False)
                        else:
                            sink.on_unresolvable_dir_fd()
                else:
                    sink.on_open(path, mode_str, from_audit=False)
            return orig_os_open(path, flags, *args, **kwargs)
        finally:
            _REPLAY_TLS.in_hook = False

    def _wrap_scandir(path: Any = None) -> Any:
        if _in_hook():
            return orig_scandir(path)
        _REPLAY_TLS.in_hook = True
        try:
            if not _caller_is_importlib(2):
                if isinstance(path, int):
                    base_dir = _resolve_dir_fd_path(path)
                    if base_dir is not None:
                        sink.on_dir_read(base_dir, from_audit=False)
                    else:
                        sink.on_unresolvable_dir_fd()
                else:
                    sink.on_dir_read(os.getcwd() if path is None else path, from_audit=False)
            return orig_scandir(path)
        finally:
            _REPLAY_TLS.in_hook = False

    def _wrap_listdir(path: Any = None) -> Any:
        if _in_hook():
            return orig_listdir(path)
        _REPLAY_TLS.in_hook = True
        try:
            if not _caller_is_importlib(2):
                if isinstance(path, int):
                    base_dir = _resolve_dir_fd_path(path)
                    if base_dir is not None:
                        sink.on_dir_read(base_dir, from_audit=False)
                    else:
                        sink.on_unresolvable_dir_fd()
                else:
                    sink.on_dir_read(os.getcwd() if path is None else path, from_audit=False)
            return orig_listdir(path)
        finally:
            _REPLAY_TLS.in_hook = False

    def _handle_stat(orig_fn: Any, path: Any, args: tuple[Any, ...], kwargs: dict[str, Any]) -> Any:
        if _in_hook() or _is_internal_runner_call(2):
            return orig_fn(path, *args, **kwargs)
        eff_path: Any = path
        dir_fd = kwargs.get("dir_fd")
        skip_rec = isinstance(path, int)
        if not skip_rec and dir_fd is not None:
            try:
                raw_p = os.fsdecode(path)
            except Exception:
                raw_p = ""
            if raw_p and os.path.isabs(raw_p):
                eff_path = path
            elif raw_p:
                base_dir = _resolve_dir_fd_path(dir_fd)
                if base_dir is not None:
                    eff_path = os.path.join(base_dir, raw_p)
                else:
                    skip_rec = True
            else:
                skip_rec = True
        try:
            st = orig_fn(path, *args, **kwargs)
        except FileNotFoundError:
            if not skip_rec:
                _REPLAY_TLS.in_hook = True
                try:
                    sink.on_stat(eff_path, None)
                finally:
                    _REPLAY_TLS.in_hook = False
            raise
        if not skip_rec:
            existence_only = _is_existence_stat_caller()
            _REPLAY_TLS.in_hook = True
            try:
                sink.on_stat(eff_path, st, existence_only=existence_only)
            finally:
                _REPLAY_TLS.in_hook = False
        return st

    def _wrap_stat(path: Any, *args: Any, **kwargs: Any) -> Any:
        return _handle_stat(orig_stat, path, args, kwargs)

    def _wrap_lstat(path: Any, *args: Any, **kwargs: Any) -> Any:
        return _handle_stat(orig_lstat, path, args, kwargs)

    if os.name == "nt":
        saved["osp_hooks"] = (
            os.path.exists,
            os.path.lexists,
            os.path.isfile,
            os.path.isdir,
            os.path.islink,
        )

        def _make_win_osp_wrapper(orig_fn: Any, stat_fn: Any) -> Any:
            def _wrap_osp(path: Any) -> Any:
                if _in_hook():
                    return orig_fn(path)
                res = orig_fn(path)
                if not isinstance(path, int) and not _is_internal_runner_call(2):
                    _REPLAY_TLS.in_hook = True
                    try:
                        try:
                            st = stat_fn(path)
                        except (OSError, ValueError, TypeError):
                            st = None
                        if st is not None or isinstance(path, (str, bytes, os.PathLike)):
                            sink.on_stat(path, st, existence_only=True)
                    finally:
                        _REPLAY_TLS.in_hook = False
                return res

            return _wrap_osp

        os.path.exists = _make_win_osp_wrapper(_ORIG_OSP_EXISTS, _ORIG_OS_STAT)  # type: ignore[assignment]
        os.path.lexists = _make_win_osp_wrapper(_ORIG_OSP_LEXISTS, _ORIG_OS_LSTAT)  # type: ignore[assignment]
        os.path.isfile = _make_win_osp_wrapper(_ORIG_OSP_ISFILE, _ORIG_OS_STAT)  # type: ignore[assignment]
        os.path.isdir = _make_win_osp_wrapper(_ORIG_OSP_ISDIR, _ORIG_OS_STAT)  # type: ignore[assignment]
        os.path.islink = _make_win_osp_wrapper(_ORIG_OSP_ISLINK, _ORIG_OS_LSTAT)  # type: ignore[assignment]

    env_classes: list[type[Any]] = [type(os.environ)]
    if hasattr(os, "environb") and type(os.environb) is not type(os.environ):
        env_classes.append(type(os.environb))
    env_cls_hooks: list[tuple[type[Any], Any, Any, Any]] = []
    for env_cls in env_classes:
        orig_gi = env_cls.__getitem__
        orig_it = env_cls.__iter__
        orig_ln = env_cls.__len__
        orig_rp = env_cls.__repr__
        env_cls_hooks.append((env_cls, orig_gi, orig_it, orig_ln, orig_rp))

        def _make_env_gi(orig_fn: Any) -> Any:
            def _wrap_env_gi(env_self: Any, key: Any) -> Any:
                if not _in_hook() and not _is_internal_runner_call(2):
                    _REPLAY_TLS.in_hook = True
                    try:
                        k_str: str | None
                        if isinstance(key, str):
                            k_str = key
                        elif isinstance(key, bytes):
                            try:
                                k_str = key.decode("utf-8")
                            except UnicodeDecodeError:
                                k_str = None
                        else:
                            k_str = None
                        if k_str is None:
                            sink.on_env_all()
                        elif k_str not in _INTERNAL_IGNORED_ENV_KEYS:
                            if any(0xD800 <= ord(ch) <= 0xDFFF for ch in k_str):
                                sink.on_env_all()
                            else:
                                sink.on_env_key(k_str)
                    finally:
                        _REPLAY_TLS.in_hook = False
                return orig_fn(env_self, key)

            return _wrap_env_gi

        def _make_env_all(orig_fn: Any) -> Any:
            def _wrap_env_all(env_self: Any) -> Any:
                if not _in_hook() and not _is_internal_runner_call(2):
                    _REPLAY_TLS.in_hook = True
                    try:
                        sink.on_env_all()
                    finally:
                        _REPLAY_TLS.in_hook = False
                return orig_fn(env_self)

            return _wrap_env_all

        env_cls.__getitem__ = _make_env_gi(orig_gi)
        env_cls.__iter__ = _make_env_all(orig_it)
        env_cls.__len__ = _make_env_all(orig_ln)
        env_cls.__repr__ = _make_env_all(orig_rp)
    saved["env_cls_hooks"] = env_cls_hooks

    def _wrap_access(path: Any, mode: int, *args: Any, **kwargs: Any) -> bool:
        res = orig_access(path, mode, *args, **kwargs)
        if not _in_hook() and not isinstance(path, int) and not _is_internal_runner_call(2):
            _REPLAY_TLS.in_hook = True
            try:
                eff_path: Any = path
                dir_fd = kwargs.get("dir_fd")
                skip_rec = False
                if dir_fd is not None:
                    try:
                        raw_p = os.fsdecode(path)
                    except Exception:
                        raw_p = ""
                    if raw_p and os.path.isabs(raw_p):
                        eff_path = path
                    elif raw_p:
                        base_dir = _resolve_dir_fd_path(dir_fd)
                        if base_dir is not None:
                            eff_path = os.path.join(base_dir, raw_p)
                        else:
                            skip_rec = True
                    else:
                        skip_rec = True
                if not skip_rec and hasattr(sink, "on_access"):
                    follow = bool(kwargs.get("follow_symlinks", True))
                    try:
                        st = _ORIG_OS_STAT(eff_path) if follow else _ORIG_OS_LSTAT(eff_path)
                    except FileNotFoundError:
                        st = None
                    except (OSError, ValueError, TypeError):
                        st = None
                        skip_rec = True
                    if not skip_rec:
                        sink.on_access(eff_path, st)
            finally:
                _REPLAY_TLS.in_hook = False
        return res

    pf_cls = importlib.machinery.PathFinder
    orig_find_spec_desc = pf_cls.__dict__["find_spec"]
    orig_find_spec_fn = orig_find_spec_desc.__func__

    @classmethod
    def _wrap_find_spec(cls: Any, fullname: str, path: Any = None, target: Any = None) -> Any:
        spec = orig_find_spec_fn(cls, fullname, path, target)
        if spec is None and not _in_hook():
            _REPLAY_TLS.in_hook = True
            try:
                tail = fullname.rsplit(".", 1)[-1]
                if tail and hasattr(sink, "_rel_if_workspace"):
                    search_paths = list(path) if path is not None else list(sys.path)
                    for base_dir in search_paths:
                        if not isinstance(base_dir, (str, bytes, os.PathLike)):
                            continue
                        bpair = sink._rel_if_workspace(base_dir)
                        if bpair is None:
                            continue
                        b_real, b_rel = bpair
                        if b_rel != "." and (
                            sink._is_cache_or_pycache(b_rel)
                            or sink._is_inside_venv_or_pkg_metadata(b_rel)
                        ):
                            continue
                        for cand in (
                            os.path.join(b_real, f"{tail}.py"),
                            os.path.join(b_real, tail, "__init__.py"),
                        ):
                            sink.on_stat(cand, None)
            finally:
                _REPLAY_TLS.in_hook = False
        return spec

    saved["pf_find_spec"] = orig_find_spec_desc
    _install_line_reader_hooks(saved)

    _ACTIVE_FS_SINK[0] = sink
    builtins.open = _wrap_bo  # type: ignore[assignment]
    io.open = _wrap_io  # type: ignore[assignment]
    os.open = _wrap_os_open  # type: ignore[assignment]
    os.scandir = _wrap_scandir  # type: ignore[assignment]
    os.listdir = _wrap_listdir  # type: ignore[assignment]
    os.stat = _wrap_stat  # type: ignore[assignment]
    os.lstat = _wrap_lstat  # type: ignore[assignment]
    os.access = _wrap_access  # type: ignore[assignment]
    pf_cls.find_spec = _wrap_find_spec  # type: ignore[method-assign]
    return saved


def _restore_fs_hooks(saved: dict[str, Any] | None) -> None:
    if not saved:
        return
    _ACTIVE_FS_SINK[0] = saved["prev_sink"]
    _restore_line_reader_hooks(saved)
    builtins.open = saved["bo"]
    io.open = saved["io"]
    os.open = saved["os_open"]
    os.scandir = saved["scandir"]
    os.listdir = saved["listdir"]
    os.stat = saved["stat"]
    os.lstat = saved["lstat"]
    if "os_access" in saved:
        os.access = saved["os_access"]
    if "pf_find_spec" in saved:
        importlib.machinery.PathFinder.find_spec = saved["pf_find_spec"]
    osp_hooks = saved.get("osp_hooks")
    if osp_hooks is not None:
        (
            os.path.exists,
            os.path.lexists,
            os.path.isfile,
            os.path.isdir,
            os.path.islink,
        ) = osp_hooks
    for env_cls, orig_gi, orig_it, orig_ln, orig_rp in saved.get("env_cls_hooks") or ():
        env_cls.__getitem__ = orig_gi
        env_cls.__iter__ = orig_it
        env_cls.__len__ = orig_ln
        env_cls.__repr__ = orig_rp


def _merge_data_read_into(dst: dict[str, dict[str, Any]], entry: dict[str, Any]) -> bool:
    rel = entry["rel_path"]
    prev = dst.get(rel)
    if prev is None:
        dst[rel] = entry
        return True
    p_mode = prev.get("mode")
    e_mode = entry.get("mode")
    if p_mode is not None and e_mode is not None and int(p_mode) != int(e_mode):
        return False
    merged_mode = p_mode if p_mode is not None else e_mode
    pb = str(prev["blake3"])
    eb = str(entry["blake3"])
    if (pb.startswith("symlink:") or eb.startswith("symlink:")) and pb != eb:
        return False
    if pb.startswith("symlink:"):
        if merged_mode is not None and p_mode is None:
            dst[rel] = {**prev, "mode": merged_mode}
        return True
    if (pb == "missing") != (eb == "missing") or (pb == "stat:dir") != (eb == "stat:dir"):
        return False
    if pb == "missing":
        return True
    pm = int(prev["mtime_ns"])
    em = int(entry["mtime_ns"])
    if pb == "stat:dir":
        if pm != 0 and em != 0 and pm != em:
            return False
        base = entry if (pm == 0 and em != 0) else prev
        dst[rel] = {**base, "mode": merged_mode} if merged_mode is not None else base
        return True
    p_is_stat = pb.startswith("stat:file:")
    e_is_stat = eb.startswith("stat:file:")
    if p_is_stat != e_is_stat:
        if int(prev["size"]) != int(entry["size"]):
            return False
        if pm != 0 and em != 0 and pm != em:
            return False
        base = entry if p_is_stat else prev
        dst[rel] = {**base, "mode": merged_mode} if merged_mode is not None else base
        return True
    if p_is_stat and e_is_stat:
        if pb != eb or (pm != 0 and em != 0 and pm != em):
            return False
        base = entry if (pm == 0 and em != 0) else prev
        dst[rel] = {**base, "mode": merged_mode} if merged_mode is not None else base
        return True
    if pb != eb:
        return False
    dst[rel] = {**entry, "mode": merged_mode} if merged_mode is not None else entry
    return True


def _append_reason(reasons: list[str], reason: str) -> None:
    clean = reason.strip()
    if clean and clean not in reasons and len(reasons) < 8:
        reasons.append(clean)


class _LruDepSlice:
    __slots__ = (
        "touched_symbols",
        "code_inspected_symbols",
        "touched_modules",
        "data_reads",
        "dir_reads",
        "used_binaries",
        "runtime_env_keys",
        "runtime_env_all",
        "non_hermetic_reasons",
        "cov_lines",
        "branch_arcs",
    )

    def __init__(
        self,
        touched_symbols: tuple[tuple[str, str], ...],
        touched_modules: tuple[str, ...],
        data_reads: tuple[dict[str, Any], ...],
        dir_reads: tuple[dict[str, Any], ...],
        used_binaries: tuple[dict[str, Any], ...],
        runtime_env_keys: tuple[str, ...],
        runtime_env_all: bool,
        non_hermetic_reasons: tuple[str, ...],
        cov_lines: tuple[tuple[str, tuple[int, ...]], ...],
        branch_arcs: tuple[tuple[str, tuple[tuple[int, int], ...]], ...],
        code_inspected_symbols: tuple[tuple[str, str], ...] = (),
    ) -> None:
        self.touched_symbols = touched_symbols
        self.code_inspected_symbols = code_inspected_symbols
        self.touched_modules = touched_modules
        self.data_reads = data_reads
        self.dir_reads = dir_reads
        self.used_binaries = used_binaries
        self.runtime_env_keys = runtime_env_keys
        self.runtime_env_all = runtime_env_all
        self.non_hermetic_reasons = non_hermetic_reasons
        self.cov_lines = cov_lines
        self.branch_arcs = branch_arcs


class _LruMissFrame:
    __slots__ = (
        "touched_symbols",
        "code_inspected_symbols",
        "touched_modules",
        "data_reads",
        "dir_reads",
        "used_binaries",
        "runtime_env_keys",
        "runtime_env_all",
        "non_hermetic_reasons",
        "cov_lines",
        "branch_arcs",
    )

    def __init__(self, fn_rel: str, fn_qn: str) -> None:
        self.touched_symbols: set[tuple[str, str]] = {(fn_rel, fn_qn)} if (fn_rel and fn_qn) else set()
        self.code_inspected_symbols: set[tuple[str, str]] = set()
        self.touched_modules: set[str] = {fn_rel} if fn_rel else set()
        self.data_reads: dict[str, dict[str, Any]] = {}
        self.dir_reads: dict[str, dict[str, Any]] = {}
        self.used_binaries: dict[str, dict[str, Any]] = {}
        self.runtime_env_keys: set[str] = set()
        self.runtime_env_all = False
        self.non_hermetic_reasons: list[str] = []
        self.cov_lines: dict[str, set[int]] = {}
        self.branch_arcs: dict[str, set[tuple[int, int]]] = {}

    def to_slice(self) -> _LruDepSlice:
        return _LruDepSlice(
            touched_symbols=tuple(sorted(self.touched_symbols)),
            touched_modules=tuple(sorted(self.touched_modules)),
            data_reads=tuple(self.data_reads[k] for k in sorted(self.data_reads)),
            dir_reads=tuple(self.dir_reads[k] for k in sorted(self.dir_reads)),
            used_binaries=tuple(self.used_binaries[k] for k in sorted(self.used_binaries)),
            runtime_env_keys=tuple(sorted(self.runtime_env_keys)),
            runtime_env_all=bool(self.runtime_env_all),
            non_hermetic_reasons=tuple(self.non_hermetic_reasons),
            cov_lines=tuple((k, tuple(sorted(v))) for k, v in sorted(self.cov_lines.items()) if v),
            branch_arcs=tuple((k, tuple(sorted(v))) for k, v in sorted(self.branch_arcs.items()) if v),
            code_inspected_symbols=tuple(sorted(self.code_inspected_symbols)),
        )

    def absorb_slice(self, dep: _LruDepSlice) -> None:
        self.touched_symbols.update(dep.touched_symbols)
        self.code_inspected_symbols.update(dep.code_inspected_symbols)
        self.touched_modules.update(dep.touched_modules)
        for dr in dep.data_reads:
            if not _merge_data_read_into(self.data_reads, dr):
                _append_reason(self.non_hermetic_reasons, f"conflicting file state: {dr['rel_path']}")
        for dd in dep.dir_reads:
            self.dir_reads[dd["rel_path"]] = dd
        for ub in dep.used_binaries:
            self.used_binaries[ub["path"]] = ub
        self.runtime_env_keys.update(dep.runtime_env_keys)
        if dep.runtime_env_all:
            self.runtime_env_all = True
        for r in dep.non_hermetic_reasons:
            _append_reason(self.non_hermetic_reasons, r)
        for k, lines in dep.cov_lines:
            self.cov_lines.setdefault(k, set()).update(lines)
        for k, arcs in dep.branch_arcs:
            self.branch_arcs.setdefault(k, set()).update(arcs)


def _norm_qualname(code: types.CodeType) -> str:
    qn = getattr(code, "co_qualname", None) or getattr(code, "co_name", "")
    if not qn or qn == "<module>":
        return ""
    if ".<locals>." in qn:
        qn = qn.split(".<locals>.", 1)[0]
    return "" if qn.startswith("<") else qn


def _match_workspace_rel(file_path: str) -> str | None:
    if not file_path or file_path.startswith("<"):
        return None
    ck = (file_path, len(_LRU_HOOK_STATE["roots"]))
    if ck in _MATCH_WORKSPACE_REL_CACHE:
        return _MATCH_WORKSPACE_REL_CACHE[ck]
    real = _resolve_real_with_tail(file_path)
    real_cmp = _path_cmp_key(real)
    res: str | None = None
    if real_cmp != _path_cmp_key(_THIS_FILE_REAL) and os.path.basename(real) != "zygote_host.py":
        for root_real, root_prefix, root_prefix_cmp in _LRU_HOOK_STATE["roots"]:
            if not real_cmp.startswith(root_prefix_cmp):
                continue
            rel = real[len(root_prefix) :].replace("\\", "/")
            parts = rel.split("/")
            if any(
                p in _SKIP_DIR_NAMES or p.startswith(".venv") or p.endswith((".dist-info", ".egg-info"))
                for p in parts
            ):
                break
            cur = root_real
            in_venv = False
            for part in parts[:-1]:
                cur = os.path.join(cur, part)
                if _orig_isfile(os.path.join(cur, "pyvenv.cfg")):
                    in_venv = True
                    break
            if in_venv:
                break
            res = rel
            break
    _MATCH_WORKSPACE_REL_CACHE[ck] = res
    return res


def _sink_is_isolated_fork(sink: Any) -> bool:
    return bool(
        sink is not None
        and getattr(sink, "_isolated_fork_file", False)
        and not sink._paused_for_this_thread()
        and not _get_lru_stack()
    )


def _wrap_workspace_lru_fn(user_fn: Callable[..., Any], maxsize: Any, typed: bool, fn_rel: str, fn_qn: str) -> Any:
    def _inner(*args: Any, **kwargs: Any) -> tuple[Any, _LruDepSlice | None]:
        sink = _ACTIVE_FS_SINK[0]
        if _sink_is_isolated_fork(sink):
            return user_fn(*args, **kwargs), None
        frame = _LruMissFrame(fn_rel, fn_qn)
        stack = _get_lru_stack()
        stack.append(frame)
        swapped_cov, cov_ctrl, saved_cov = _wrap_cov_ctrl_swap(sink, frame)
        try:
            res = user_fn(*args, **kwargs)
        finally:
            stack.pop()
            _restore_cov_ctrl_swap(swapped_cov, cov_ctrl, saved_cov, frame)
        dep_slice = frame.to_slice()
        if stack:
            stack[-1].absorb_slice(dep_slice)
        return res, dep_slice

    c_cached = _ORIG_FUNCTOOLS_LRU_CACHE(maxsize=maxsize, typed=typed)(_inner)

    def _outer(*args: Any, **kwargs: Any) -> Any:
        res, dep_slice = c_cached(*args, **kwargs)
        if dep_slice is not None:
            stack = _get_lru_stack()
            if stack:
                stack[-1].absorb_slice(dep_slice)
            sink = _ACTIVE_FS_SINK[0]
            if sink is not None:
                sink.absorb_lru_slice(dep_slice)
        return res

    functools.update_wrapper(_outer, user_fn)
    _outer.cache_info = c_cached.cache_info  # type: ignore[attr-defined]
    _outer.cache_clear = c_cached.cache_clear  # type: ignore[attr-defined]
    _outer.cache_parameters = c_cached.cache_parameters  # type: ignore[attr-defined]
    _outer._ryjin_lru_wrapped = True  # type: ignore[attr-defined]
    return _outer


def _maybe_wrap_existing_lru_obj(obj: Any) -> Any:
    if obj is None or getattr(obj, "_ryjin_lru_wrapped", False):
        return obj
    if not (hasattr(obj, "cache_parameters") and hasattr(obj, "cache_clear") and hasattr(obj, "__wrapped__")):
        return obj
    user_fn = getattr(obj, "__wrapped__", None)
    prev_hook = _in_hook()
    _REPLAY_TLS.in_hook = True
    try:
        code = getattr(user_fn, "__code__", None)
    finally:
        _REPLAY_TLS.in_hook = prev_hook
    if code is None:
        return obj
    fn_rel = _match_workspace_rel(code.co_filename)
    if fn_rel is None:
        return obj
    try:
        params = obj.cache_parameters()
        maxsize = params.get("maxsize", 128)
        typed = bool(params.get("typed", False))
        obj.cache_clear()
    except Exception:
        return obj
    return _wrap_workspace_lru_fn(user_fn, maxsize, typed, fn_rel, _norm_qualname(code))


_COV_SWAP_LOCK = threading.Lock()
_COV_SWAP_OWNER: list[int | None] = [None]
_COV_SWAP_DEPTH: list[int] = [0]


def _wrap_cov_ctrl_swap(sink: Any, frame: _LruMissFrame) -> tuple[bool, Any, tuple[Any, ...] | None]:
    cov_ctrl = getattr(sink, "cov_ctrl", None) if sink is not None else None
    if cov_ctrl is None:
        return False, None, None
    enable_cov = bool(getattr(sink, "enable_cov", False))
    if not (enable_cov and hasattr(cov_ctrl, "cov_hits")):
        return False, None, None
    tid = threading.get_ident()
    with _COV_SWAP_LOCK:
        if _COV_SWAP_OWNER[0] is not None and _COV_SWAP_OWNER[0] != tid:
            return False, None, None
        _COV_SWAP_OWNER[0] = tid
        _COV_SWAP_DEPTH[0] += 1
        saved_cov: tuple[Any, ...] = (
            cov_ctrl.cov_hits,
            cov_ctrl.branch_arcs,
            cov_ctrl._code_hit_sets,
            cov_ctrl._code_arc_sets,
            cov_ctrl._bound_code_ids,
            getattr(cov_ctrl, "_legacy_first_dst", None),
        )
        cov_ctrl.cov_hits = frame.cov_lines
        cov_ctrl.branch_arcs = frame.branch_arcs
        cov_ctrl._code_hit_sets = {}
        cov_ctrl._code_arc_sets = {}
        cov_ctrl._bound_code_ids = set()
        if saved_cov[5] is not None:
            cov_ctrl._legacy_first_dst = {}
        mon = getattr(cov_ctrl, "_mon", None)
        if mon is not None:
            try:
                mon.restart_events()
            except Exception:
                pass
    return True, cov_ctrl, saved_cov


def _restore_cov_ctrl_swap(swapped_cov: bool, cov_ctrl: Any, saved_cov: tuple[Any, ...] | None, frame: _LruMissFrame) -> None:
    if not swapped_cov or cov_ctrl is None or saved_cov is None:
        return
    with _COV_SWAP_LOCK:
        prev_hits, prev_br, prev_ch, prev_ca, prev_ids, prev_leg = saved_cov
        for k, lines in frame.cov_lines.items():
            prev_hits.setdefault(k, set()).update(lines)
        for k, arcs in frame.branch_arcs.items():
            prev_br.setdefault(k, set()).update(arcs)
        cov_ctrl.cov_hits = prev_hits
        cov_ctrl.branch_arcs = prev_br
        cov_ctrl._code_hit_sets = prev_ch
        cov_ctrl._code_arc_sets = prev_ca
        cov_ctrl._bound_code_ids = prev_ids
        if prev_leg is not None:
            cov_ctrl._legacy_first_dst = prev_leg
        mon = getattr(cov_ctrl, "_mon", None)
        if mon is not None:
            try:
                mon.restart_events()
            except Exception:
                pass
        _COV_SWAP_DEPTH[0] = max(0, _COV_SWAP_DEPTH[0] - 1)
        if _COV_SWAP_DEPTH[0] == 0:
            _COV_SWAP_OWNER[0] = None


class _ReplayCachedProperty(_ORIG_FUNCTOOLS_CACHED_PROPERTY):  # type: ignore[misc]
    """Data-descriptor wrapper for `functools.cached_property` that replays first-hit deps."""

    @staticmethod
    def _cleanup_inst(
        dep_slices: dict[int, _LruDepSlice],
        finalizers: dict[int, weakref.finalize],
        inst_id: int,
    ) -> None:
        dep_slices.pop(inst_id, None)
        finalizers.pop(inst_id, None)

    def __init__(self, func: Callable[..., Any]) -> None:
        super().__init__(func)
        self._ryjin_dep_slices: dict[int, _LruDepSlice] = {}
        self._ryjin_finalizers: dict[int, weakref.finalize] = {}
        self._ryjin_cp_wrapped = True
        prev_hook = _in_hook()
        _REPLAY_TLS.in_hook = True
        try:
            code = getattr(func, "__code__", None)
        finally:
            _REPLAY_TLS.in_hook = prev_hook
        self._ryjin_rel = _match_workspace_rel(code.co_filename) if code is not None else None
        self._ryjin_qn = _norm_qualname(code) if code is not None else ""

    def _get_or_compute(self, instance: Any, inst_id: int, cache: dict[str, Any]) -> Any:
        if self.attrname in cache:
            dep = self._ryjin_dep_slices.get(inst_id)
            if dep is not None:
                stack = _get_lru_stack()
                if stack:
                    stack[-1].absorb_slice(dep)
                sink = _ACTIVE_FS_SINK[0]
                if sink is not None:
                    sink.absorb_lru_slice(dep)
            return cache[self.attrname]
        if self._ryjin_rel is None:
            val = self.func(instance)
            cache[self.attrname] = val
            return val
        sink = _ACTIVE_FS_SINK[0]
        if _sink_is_isolated_fork(sink):
            val = self.func(instance)
            cache[self.attrname] = val
            return val
        frame = _LruMissFrame(self._ryjin_rel, self._ryjin_qn)
        stack = _get_lru_stack()
        stack.append(frame)
        swapped_cov, cov_ctrl, saved_cov = _wrap_cov_ctrl_swap(sink, frame)
        try:
            val = self.func(instance)
        finally:
            stack.pop()
            _restore_cov_ctrl_swap(swapped_cov, cov_ctrl, saved_cov, frame)
        dep_slice = frame.to_slice()
        self._ryjin_dep_slices[inst_id] = dep_slice
        if inst_id not in self._ryjin_finalizers:
            try:
                self._ryjin_finalizers[inst_id] = weakref.finalize(
                    instance,
                    _ReplayCachedProperty._cleanup_inst,
                    self._ryjin_dep_slices,
                    self._ryjin_finalizers,
                    inst_id,
                )
            except TypeError:
                pass
        cache[self.attrname] = val
        if stack:
            stack[-1].absorb_slice(dep_slice)
        if sink is not None:
            sink.absorb_lru_slice(dep_slice)
        return val

    def __get__(self, instance: Any, owner: type[Any] | None = None) -> Any:
        if instance is None:
            return self
        if self.attrname is None:
            raise TypeError(
                "Cannot use cached_property instance without calling __set_name__ on it."
            )
        inst_id = id(instance)
        cache = instance.__dict__
        if self.attrname in cache:
            dep = self._ryjin_dep_slices.get(inst_id)
            if dep is not None:
                stack = _get_lru_stack()
                if stack:
                    stack[-1].absorb_slice(dep)
                sink = _ACTIVE_FS_SINK[0]
                if sink is not None:
                    sink.absorb_lru_slice(dep)
            return cache[self.attrname]
        lock = getattr(self, "lock", None)
        if lock is not None:
            with lock:
                return self._get_or_compute(instance, inst_id, cache)
        return self._get_or_compute(instance, inst_id, cache)

    def __set__(self, instance: Any, value: Any) -> None:
        if self.attrname is None:
            raise TypeError("Cannot assign cached_property without attribute name.")
        instance.__dict__[self.attrname] = value
        inst_id = id(instance)
        self._ryjin_dep_slices.pop(inst_id, None)
        fin = self._ryjin_finalizers.pop(inst_id, None)
        if fin is not None:
            fin.detach()

    def __delete__(self, instance: Any) -> None:
        if self.attrname is None:
            raise TypeError("Cannot delete cached_property without attribute name.")
        instance.__dict__.pop(self.attrname, None)
        inst_id = id(instance)
        self._ryjin_dep_slices.pop(inst_id, None)
        fin = self._ryjin_finalizers.pop(inst_id, None)
        if fin is not None:
            fin.detach()


_LOAD_GLOBAL_CACHE: dict[tuple[int, int, str], bool] = {}


def _code_uses_load_global(code: types.CodeType) -> bool:
    ckey = (id(code), code.co_firstlineno, code.co_name)
    cached = _LOAD_GLOBAL_CACHE.get(ckey)
    if cached is not None:
        return cached
    uses = False
    try:
        for ins in dis.get_instructions(code):
            if ins.opname == "LOAD_GLOBAL":
                uses = True
                break
    except Exception:
        pass
    _LOAD_GLOBAL_CACHE[ckey] = uses
    return uses


def _get_code_replay_meta(code: types.CodeType) -> tuple[str, int]:
    """Return `(norm_qualname, cache_kind)` where kind is 0=stateless, 1=closure, 2=method, 3=global."""
    ckey = (id(code), code.co_firstlineno, code.co_name)
    cached = _CODE_REPLAY_META.get(ckey)
    if cached is not None:
        return cached
    qn = _norm_qualname(code)
    kind = 0
    if qn and not qn.endswith(".__init__"):
        if code.co_freevars:
            kind = 1
        else:
            has_global = False
            has_attr_or_subscr = False
            has_mut_name = bool(_MUTATING_METHODS.intersection(code.co_names)) or any(
                n in code.co_names for n in ("setattr", "delattr", "__setattr__", "__setitem__")
            )
            try:
                for ins in dis.get_instructions(code):
                    op = ins.opname
                    if op == "STORE_GLOBAL":
                        has_global = True
                        break
                    if op in _STATEFUL_OPNAMES:
                        has_attr_or_subscr = True
            except Exception:
                pass
            if has_global:
                kind = 3
            elif "." in qn and code.co_argcount >= 1 and (has_attr_or_subscr or has_mut_name):
                kind = 2
            elif has_attr_or_subscr or has_mut_name:
                kind = 3
    res = (qn, kind)
    _CODE_REPLAY_META[ckey] = res
    return res


def _uses_class_mutable_state(cls: type[Any], code: types.CodeType) -> bool:
    if "__class__" in code.co_names:
        return True
    for name in code.co_names:
        found = False
        val: Any = None
        for base in cls.__mro__:
            if name in base.__dict__:
                val = base.__dict__[name]
                found = True
                break
        if found and (
            isinstance(val, (dict, list, set, bytearray))
            or (
                val is not None
                and not isinstance(
                    val,
                    (
                        int,
                        float,
                        complex,
                        str,
                        bytes,
                        tuple,
                        frozenset,
                        bool,
                        type,
                        types.FunctionType,
                        types.BuiltinFunctionType,
                        classmethod,
                        staticmethod,
                        property,
                        _ORIG_FUNCTOOLS_CACHED_PROPERTY,
                        _ReplayCustomDescriptor,
                    ),
                )
                and not hasattr(val, "__get__")
            )
        ):
            return True
    return False


def _cleanup_recv_bucket(key: tuple[Any, ...]) -> None:
    _WORKER_SYMBOL_IO.pop(key, None)
    _WORKER_RECV_FINALIZERS.pop(key, None)


def _frame_state_key(
    fr: Any,
    code: types.CodeType,
    rel: str,
    qn: str,
    kind: int,
) -> tuple[Any, ...] | None:
    if kind == 3:
        return (rel, qn, 0)
    if kind == 1:
        raw_qn = getattr(code, "co_qualname", None) or code.co_name
        return (rel, raw_qn, id(code))
    if kind == 2:
        if not code.co_varnames:
            return None
        recv = fr.f_locals.get(code.co_varnames[0])
        if recv is None:
            return None
        if isinstance(recv, type):
            return (rel, qn, "__cls__", recv.__module__, recv.__qualname__)
        cls = type(recv)
        if _uses_class_mutable_state(cls, code):
            return (rel, qn, "__cls__", cls.__module__, cls.__qualname__)
        key = (rel, qn, id(recv))
        if key not in _WORKER_RECV_FINALIZERS:
            try:
                _WORKER_RECV_FINALIZERS[key] = weakref.finalize(recv, _cleanup_recv_bucket, key)
            except TypeError:
                # Receivers without weakref support (e.g. __slots__ without __weakref__)
                # share a conservative per-method bucket so dependencies are never dropped.
                return (rel, qn, "__unweakref__", cls.__module__, cls.__qualname__)
        return key
    return None


def _find_frame_for_code(code: types.CodeType) -> Any:
    try:
        fr: Any = sys._getframe(2)
    except ValueError:
        return None
    for _ in range(6):
        if fr is None:
            return None
        if fr.f_code is code:
            return fr
        fr = fr.f_back
    return None


def _get_or_create_io_bucket(key: tuple[Any, ...]) -> dict[str, Any]:
    bucket = _WORKER_SYMBOL_IO.get(key)
    if bucket is None:
        bucket = {
            "data": {},
            "dirs": {},
            "env_keys": set(),
            "env_all": False,
            "symbols": set(),
            "modules": set(),
        }
        _WORKER_SYMBOL_IO[key] = bucket
    return bucket


def _is_super_descriptor_caller() -> bool:
    try:
        fr: Any = sys._getframe(2)
    except ValueError:
        return False
    if fr is None:
        return False
    cur_ins = None
    try:
        for ins in dis.get_instructions(fr.f_code):
            if ins.offset <= fr.f_lasti:
                cur_ins = ins
            else:
                break
    except Exception:
        return False
    if cur_ins is None:
        return False
    if cur_ins.opname == "LOAD_SUPER_ATTR":
        return True
    return (
        sys.version_info < (3, 12)
        and cur_ins.opname == "LOAD_ATTR"
        and ("super" in fr.f_code.co_names or any(isinstance(v, super) for v in fr.f_locals.values()))
    )


class _ReplayCustomDescriptor:
    """Wraps workspace non-data descriptors that cache into `instance.__dict__`."""

    @staticmethod
    def _cleanup_inst(
        dep_slices: dict[int, _LruDepSlice],
        finalizers: dict[int, weakref.finalize],
        inst_id: int,
    ) -> None:
        dep_slices.pop(inst_id, None)
        finalizers.pop(inst_id, None)

    def __init__(self, inner: Any, attrname: str, rel: str, qn: str) -> None:
        self._inner = inner
        self._attrname = attrname
        self._rel = rel
        self._qn = qn
        self._dep_slices: dict[int, _LruDepSlice] = {}
        self._finalizers: dict[int, weakref.finalize] = {}
        self._ryjin_desc_wrapped = True

    def __get__(self, instance: Any, owner: type[Any] | None = None) -> Any:
        if instance is None:
            return self._inner.__get__(None, owner)
        d = getattr(instance, "__dict__", None)
        inst_id = id(instance)
        if isinstance(d, dict) and self._attrname in d and not _is_super_descriptor_caller():
            dep = self._dep_slices.get(inst_id)
            if dep is not None:
                stack = _get_lru_stack()
                if stack:
                    stack[-1].absorb_slice(dep)
                sink = _ACTIVE_FS_SINK[0]
                if sink is not None:
                    sink.absorb_lru_slice(dep)
            return d[self._attrname]
        sink = _ACTIVE_FS_SINK[0]
        if _sink_is_isolated_fork(sink):
            return self._inner.__get__(instance, owner)
        frame = _LruMissFrame(self._rel, self._qn)
        stack = _get_lru_stack()
        stack.append(frame)
        swapped_cov, cov_ctrl, saved_cov = _wrap_cov_ctrl_swap(sink, frame)
        try:
            val = self._inner.__get__(instance, owner)
        finally:
            stack.pop()
            _restore_cov_ctrl_swap(swapped_cov, cov_ctrl, saved_cov, frame)
        dep_slice = frame.to_slice()
        if isinstance(d, dict) and self._attrname in d and not _is_super_descriptor_caller():
            self._dep_slices[inst_id] = dep_slice
            if inst_id not in self._finalizers:
                try:
                    self._finalizers[inst_id] = weakref.finalize(
                        instance,
                        _ReplayCustomDescriptor._cleanup_inst,
                        self._dep_slices,
                        self._finalizers,
                        inst_id,
                    )
                except TypeError:
                    pass
        if stack:
            stack[-1].absorb_slice(dep_slice)
        if sink is not None:
            sink.absorb_lru_slice(dep_slice)
        return val

    def __set__(self, instance: Any, value: Any) -> None:
        instance.__dict__[self._attrname] = value
        inst_id = id(instance)
        self._dep_slices.pop(inst_id, None)
        fin = self._finalizers.pop(inst_id, None)
        if fin is not None:
            fin.detach()

    def __delete__(self, instance: Any) -> None:
        d = instance.__dict__
        if self._attrname not in d:
            raise AttributeError(self._attrname)
        del d[self._attrname]
        inst_id = id(instance)
        self._dep_slices.pop(inst_id, None)
        fin = self._finalizers.pop(inst_id, None)
        if fin is not None:
            fin.detach()


def _maybe_wrap_custom_descriptor(attr_val: Any, cname: str) -> Any:
    if isinstance(
        attr_val,
        (
            types.FunctionType,
            types.MethodType,
            classmethod,
            staticmethod,
            property,
            _ORIG_FUNCTOOLS_CACHED_PROPERTY,
            _ReplayCustomDescriptor,
            _ReplayCachedProperty,
        ),
    ):
        return attr_val
    desc_cls = type(attr_val)
    if getattr(desc_cls, "__module__", "") == "builtins":
        return attr_val
    if hasattr(desc_cls, "__set__") or hasattr(desc_cls, "__delete__"):
        return attr_val
    get_fn = getattr(desc_cls, "__get__", None)
    code = getattr(get_fn, "__code__", None)
    if code is None:
        return attr_val
    if not any(n in code.co_names for n in ("__dict__", "setattr", "vars")):
        return attr_val
    rel = _match_workspace_rel(code.co_filename)
    if rel is None:
        return attr_val
    return _ReplayCustomDescriptor(attr_val, cname, rel, _norm_qualname(code))


def _wrap_module_lru_and_descriptors(mod: types.ModuleType) -> None:
    mod_file = getattr(mod, "__file__", None)
    if not isinstance(mod_file, str) or _match_workspace_rel(mod_file) is None:
        return
    mod_dict = getattr(mod, "__dict__", None)
    if not isinstance(mod_dict, dict):
        return
    for attr_name, attr_val in list(mod_dict.items()):
        wrapped = _maybe_wrap_existing_lru_obj(attr_val)
        if wrapped is not attr_val:
            try:
                setattr(mod, attr_name, wrapped)
            except Exception:
                pass
        elif isinstance(attr_val, type) and getattr(attr_val, "__module__", None) == getattr(mod, "__name__", None):
            for cname, cval in list(vars(attr_val).items()):
                if isinstance(cval, (staticmethod, classmethod)):
                    inner_w = _maybe_wrap_existing_lru_obj(cval.__func__)
                    if inner_w is not cval.__func__:
                        try:
                            setattr(attr_val, cname, type(cval)(inner_w))
                        except Exception:
                            pass
                elif (
                    isinstance(cval, _ORIG_FUNCTOOLS_CACHED_PROPERTY)
                    and not getattr(cval, "_ryjin_cp_wrapped", False)
                ):
                    try:
                        rcp = _ReplayCachedProperty(cval.func)
                        rcp.attrname = getattr(cval, "attrname", None) or cname
                        setattr(attr_val, cname, rcp)
                    except Exception:
                        pass
                else:
                    cw = _maybe_wrap_existing_lru_obj(cval)
                    if cw is not cval:
                        try:
                            setattr(attr_val, cname, cw)
                        except Exception:
                            pass
                    else:
                        dw = _maybe_wrap_custom_descriptor(cval, cname)
                        if dw is not cval:
                            try:
                                setattr(attr_val, cname, dw)
                            except Exception:
                                pass


def _install_exec_module_hooks() -> None:
    if _EXEC_MODULE_HOOK_INSTALLED[0]:
        return
    _EXEC_MODULE_HOOK_INSTALLED[0] = True

    def _wrap_loader_cls(loader_cls: Any) -> None:
        orig_exec = getattr(loader_cls, "exec_module", None)
        if orig_exec is None or getattr(orig_exec, "_ryjin_exec_wrapped", False):
            return

        def _exec_module_wrapped(loader_self: Any, module: types.ModuleType) -> Any:
            mfile = getattr(module, "__file__", None)
            mod_rel = _match_workspace_rel(mfile) if isinstance(mfile, str) else None
            if (
                mod_rel is None
                or not mod_rel.endswith(".py")
                or mod_rel == "tests/data"
                or mod_rel.startswith("tests/data/")
            ):
                return orig_exec(loader_self, module)
            frame = _LruMissFrame(mod_rel, "")
            stack = _get_lru_stack()
            stack.append(frame)
            try:
                res = orig_exec(loader_self, module)
                prev_hook = _in_hook()
                _REPLAY_TLS.in_hook = True
                try:
                    _wrap_module_lru_and_descriptors(module)
                finally:
                    _REPLAY_TLS.in_hook = prev_hook
                return res
            finally:
                stack.pop()
                dep_slice = frame.to_slice()
                _MODULE_IMPORT_DEPS[mod_rel] = dep_slice
                if stack:
                    stack[-1].absorb_slice(dep_slice)
                sink = _ACTIVE_FS_SINK[0]
                if sink is not None and hasattr(sink, "on_module_imported"):
                    sink.on_module_imported(mod_rel, dep_slice)

        _exec_module_wrapped._ryjin_exec_wrapped = True  # type: ignore[attr-defined]
        loader_cls.exec_module = _exec_module_wrapped

    try:
        import importlib._bootstrap_external as _imp_ext

        _wrap_loader_cls(_imp_ext.SourceFileLoader)
    except Exception:
        pass
    arw_mod = sys.modules.get("_pytest.assertion.rewrite")
    if arw_mod is not None:
        hook_cls = getattr(arw_mod, "AssertionRewritingHook", None)
        if hook_cls is not None:
            _wrap_loader_cls(hook_cls)


def record_shared_fixture_hit(fdef: Any) -> None:
    """Absorb cached dependency slice when a direct-call path reuses a shared fixture result."""
    sink = _ACTIVE_FS_SINK[0]
    if sink is None:
        return
    dep = _SHARED_FIXTURE_DEPS.get(id(fdef))
    if dep is None:
        return
    stack = _get_lru_stack()
    if stack:
        stack[-1].absorb_slice(dep)
    if hasattr(sink, "absorb_lru_slice"):
        sink.absorb_lru_slice(dep)


def run_shared_fixture_setup(fdef: Any, fn: Callable[..., Any], args: tuple[Any, ...]) -> Any:
    """Run a direct-call shared fixture inside a dependency frame and cache its slice."""
    sink = _ACTIVE_FS_SINK[0]
    if sink is None:
        return fn(*args)
    fix_code = getattr(fn, "__code__", None)
    fix_rel = _match_workspace_rel(fix_code.co_filename) if fix_code is not None else None
    fix_qn = _norm_qualname(fix_code) if fix_code is not None else ""
    fix_frame = _LruMissFrame(fix_rel or "", fix_qn if fix_rel else "")
    stack = _get_lru_stack()
    stack.append(fix_frame)
    swapped_cov, cov_ctrl, saved_cov = _wrap_cov_ctrl_swap(sink, fix_frame)
    try:
        return fn(*args)
    finally:
        stack.pop()
        _restore_cov_ctrl_swap(swapped_cov, cov_ctrl, saved_cov, fix_frame)
        dep_slice = fix_frame.to_slice()
        _SHARED_FIXTURE_DEPS[id(fdef)] = dep_slice
        if stack:
            stack[-1].absorb_slice(dep_slice)
        if hasattr(sink, "absorb_lru_slice"):
            sink.absorb_lru_slice(dep_slice)


def install_replay_lru_cache_hook(root_real: str) -> None:
    """Wrap first-party `lru_cache`, `cache`, `cached_property`, and module imports to propagate replay deps."""
    rr = _resolve_real_with_tail(root_real)
    prefix = rr if rr.endswith(os.sep) else rr + os.sep
    entry = (rr, prefix, _path_cmp_key(prefix))
    if entry not in _LRU_HOOK_STATE["roots"]:
        _LRU_HOOK_STATE["roots"].append(entry)
        _MATCH_WORKSPACE_REL_CACHE.clear()
    _install_exec_module_hooks()
    if not _LRU_HOOK_STATE["installed"]:
        def _hooked_lru_cache(maxsize: Any = 128, typed: bool = False) -> Any:
            if callable(maxsize) and not isinstance(maxsize, bool):
                user_fn = maxsize
                prev_hook = _in_hook()
                _REPLAY_TLS.in_hook = True
                try:
                    code = getattr(user_fn, "__code__", None)
                finally:
                    _REPLAY_TLS.in_hook = prev_hook
                fn_rel = _match_workspace_rel(code.co_filename) if code is not None else None
                if fn_rel is not None and code is not None:
                    return _wrap_workspace_lru_fn(user_fn, 128, bool(typed), fn_rel, _norm_qualname(code))
                return _ORIG_FUNCTOOLS_LRU_CACHE(user_fn, typed=typed)

            def _decorating(user_fn: Callable[..., Any]) -> Any:
                prev_hook = _in_hook()
                _REPLAY_TLS.in_hook = True
                try:
                    code = getattr(user_fn, "__code__", None)
                finally:
                    _REPLAY_TLS.in_hook = prev_hook
                fn_rel = _match_workspace_rel(code.co_filename) if code is not None else None
                if fn_rel is not None and code is not None:
                    return _wrap_workspace_lru_fn(user_fn, maxsize, typed, fn_rel, _norm_qualname(code))
                return _ORIG_FUNCTOOLS_LRU_CACHE(maxsize=maxsize, typed=typed)(user_fn)

            return _decorating

        def _hooked_cache(user_fn: Callable[..., Any]) -> Any:
            return _hooked_lru_cache(maxsize=None)(user_fn)

        functools.lru_cache = _hooked_lru_cache  # type: ignore[assignment]
        functools.cache = _hooked_cache  # type: ignore[assignment]
        functools.cached_property = _ReplayCachedProperty  # type: ignore[assignment]
        _LRU_HOOK_STATE["installed"] = True

    for mod in list(sys.modules.values()):
        _wrap_module_lru_and_descriptors(mod)


_BINARY_HASH_CACHE: dict[tuple[str, int, int], str] = {}
_PURE_BIN_SUBCOMMANDS = frozenset({"format", "check", "version"})
_PURE_BIN_SCALAR_VALUE_FLAGS = frozenset({
    "-l",
    "--line-length",
    "-t",
    "--target-version",
    "--select",
    "--extend-select",
    "--ignore",
    "--extend-ignore",
    "--fixable",
    "--unfixable",
    "--profile",
    "--color",
    "--output-format",
    "--range",
    "--tab-width",
    "--indent-width",
    "--quote-style",
    "--line-ending",
    "--encoding",
    "-m",
    "--multi-line",
})
_PURE_BIN_PATH_WRITE_FLAGS = frozenset({"-o", "--output-file", "--cache-dir"})


_STATIC_NON_HERMETIC_CACHE: dict[tuple[str, int, int], tuple[dict[str, str], bool]] = {}
_STATIC_SUBPROC_NAMES = frozenset({
    "subprocess",
    "Popen",
    "create_subprocess_exec",
    "create_subprocess_shell",
    "multiprocessing",
    "ProcessPoolExecutor",
})
_MUTATING_METHODS = frozenset({
    "append",
    "extend",
    "insert",
    "pop",
    "remove",
    "clear",
    "update",
    "setdefault",
    "add",
    "discard",
    "difference_update",
    "intersection_update",
    "symmetric_difference_update",
})
_DYNAMIC_SCAN_ATTRS = frozenset({"glob", "rglob", "listdir", "scandir", "walk", "iterdir"})
_SAFE_PARAMETRIZE_FUNCS = frozenset({"range", "zip", "enumerate", "tuple", "list", "set", "dict", "frozenset"})
_COLLECTION_HOOK_NAMES = frozenset({
    "pytest_generate_tests",
    "pytest_collection_modifyitems",
    "pytest_pycollect_makeitem",
})


def _is_constant_expr(node: ast.AST, const_names: set[str]) -> bool:
    if isinstance(node, ast.Constant):
        return True
    if isinstance(node, ast.Name):
        return node.id in const_names
    if isinstance(node, (ast.List, ast.Tuple, ast.Set)):
        return all(_is_constant_expr(e, const_names) for e in node.elts)
    if isinstance(node, ast.Dict):
        return all(
            (k is None or _is_constant_expr(k, const_names)) and _is_constant_expr(v, const_names)
            for k, v in zip(node.keys, node.values)
        )
    if isinstance(node, ast.UnaryOp) and isinstance(node.op, (ast.UAdd, ast.USub, ast.Not, ast.Invert)):
        return _is_constant_expr(node.operand, const_names)
    if isinstance(node, ast.BinOp) and isinstance(
        node.op, (ast.Add, ast.Sub, ast.Mult, ast.Div, ast.FloorDiv, ast.Mod, ast.Pow, ast.BitOr)
    ):
        return _is_constant_expr(node.left, const_names) and _is_constant_expr(node.right, const_names)
    if isinstance(node, ast.Call):
        fn = node.func
        is_safe_fn = (isinstance(fn, ast.Name) and fn.id in _SAFE_PARAMETRIZE_FUNCS) or (
            isinstance(fn, ast.Attribute) and fn.attr == "param"
        )
        if not is_safe_fn:
            return False
        return all(_is_constant_expr(a, const_names) for a in node.args) and all(
            _is_constant_expr(kw.value, const_names) for kw in node.keywords
        )
    return False


def _has_dynamic_parametrize_or_scan(tree: ast.Module, const_names: set[str]) -> bool:
    for node in tree.body:
        if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)) and node.name in _COLLECTION_HOOK_NAMES:
            return True
        if isinstance(node, ast.ClassDef):
            for child in node.body:
                if isinstance(child, (ast.FunctionDef, ast.AsyncFunctionDef)) and child.name in _COLLECTION_HOOK_NAMES:
                    return True
        if isinstance(node, (ast.Assign, ast.AnnAssign, ast.AugAssign, ast.Expr, ast.If, ast.For)):
            for cur in ast.walk(node):
                if isinstance(cur, ast.Attribute) and cur.attr in _DYNAMIC_SCAN_ATTRS:
                    return True
                if isinstance(cur, ast.Name) and cur.id in _DYNAMIC_SCAN_ATTRS:
                    return True
        decorators: list[ast.expr] = []
        if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef)):
            decorators.extend(node.decorator_list)
            if isinstance(node, ast.ClassDef):
                for child in node.body:
                    if isinstance(child, (ast.FunctionDef, ast.AsyncFunctionDef)):
                        decorators.extend(child.decorator_list)
        for dec in decorators:
            if not isinstance(dec, ast.Call):
                continue
            fn = dec.func
            if isinstance(fn, ast.Attribute) and fn.attr == "parametrize":
                argvals = dec.args[1] if len(dec.args) >= 2 else None
                if argvals is None:
                    for kw in dec.keywords:
                        if kw.arg == "argvalues":
                            argvals = kw.value
                            break
                if argvals is None or not _is_constant_expr(argvals, const_names):
                    return True
    return False


def _analyze_file_partial_safety(file_path: str) -> tuple[dict[str, str], bool]:
    """Return `(static_non_hermetic_def_reasons, allows_partial_replay)` for `file_path`."""
    file_path = os.path.normpath(file_path)
    try:
        st = _ORIG_OS_STAT(file_path)
        key = (file_path, int(st.st_size), int(st.st_mtime_ns))
    except OSError:
        return {}, False
    cached = _STATIC_NON_HERMETIC_CACHE.get(key)
    if cached is not None:
        return cached
    try:
        with _ORIG_BUILTIN_OPEN(file_path, "rb") as fh:
            tree = ast.parse(fh.read(), filename=file_path)
    except Exception:
        return {}, False

    os_aliases: set[str] = set()
    sys_aliases: set[str] = set()
    sys_mod_aliases: set[str] = set()
    module_names: set[str] = set()
    class_attrs: dict[str, set[str]] = {}
    const_names: set[str] = set()
    for node in tree.body:
        if isinstance(node, ast.Import):
            for alias in node.names:
                if alias.name == "os":
                    os_aliases.add(alias.asname or "os")
                elif alias.name == "sys":
                    sys_mod_aliases.add(alias.asname or "sys")
        elif isinstance(node, ast.ImportFrom) and node.module == "os":
            for alias in node.names:
                if alias.name == "system":
                    sys_aliases.add(alias.asname or "system")
        elif isinstance(node, ast.ClassDef):
            module_names.add(node.name)
            attrs: set[str] = set()
            for child in node.body:
                if isinstance(child, ast.Assign):
                    for tgt in child.targets:
                        if isinstance(tgt, ast.Name):
                            attrs.add(tgt.id)
                elif isinstance(child, (ast.AnnAssign, ast.AugAssign)) and isinstance(child.target, ast.Name):
                    attrs.add(child.target.id)
            class_attrs[node.name] = attrs
        elif isinstance(node, ast.Assign):
            is_c = _is_constant_expr(node.value, const_names)
            for tgt in node.targets:
                if isinstance(tgt, ast.Name):
                    module_names.add(tgt.id)
                    if is_c:
                        const_names.add(tgt.id)
                    else:
                        const_names.discard(tgt.id)
        elif isinstance(node, ast.AnnAssign) and isinstance(node.target, ast.Name):
            module_names.add(node.target.id)
            if node.value is not None and _is_constant_expr(node.value, const_names):
                const_names.add(node.target.id)
            else:
                const_names.discard(node.target.id)

    if _has_dynamic_parametrize_or_scan(tree, const_names):
        result: tuple[dict[str, str], bool] = ({}, False)
        _STATIC_NON_HERMETIC_CACHE[key] = result
        return result

    def _scan_body(
        body: list[ast.stmt],
        cls_name: str | None = None,
        first_arg: str | None = None,
        is_cls_method: bool = False,
    ) -> tuple[str, bool, set[str]]:
        cls_attr_set = class_attrs.get(cls_name, set()) if cls_name is not None else set()

        def _is_shared_cls_attr_expr(expr: ast.AST) -> bool:
            if not isinstance(expr, ast.Attribute) or not first_arg:
                return False
            if isinstance(expr.value, ast.Name) and expr.value.id == first_arg:
                return is_cls_method or (expr.attr in cls_attr_set)
            if (
                isinstance(expr.value, ast.Attribute)
                and isinstance(expr.value.value, ast.Name)
                and expr.value.value.id == first_arg
                and expr.value.attr == "__class__"
            ):
                return True
            if (
                isinstance(expr.value, ast.Call)
                and isinstance(expr.value.func, ast.Name)
                and expr.value.func.id == "type"
                and len(expr.value.args) == 1
                and isinstance(expr.value.args[0], ast.Name)
                and expr.value.args[0].id == first_arg
            ):
                return True
            return False

        def _target_mutates_shared(tgt: ast.AST) -> bool:
            cur_t = tgt
            while isinstance(cur_t, (ast.Subscript, ast.Attribute)):
                if _is_shared_cls_attr_expr(cur_t):
                    return True
                if isinstance(cur_t.value, ast.Name) and cur_t.value.id in module_names:
                    return True
                if (
                    isinstance(cur_t, ast.Subscript)
                    and isinstance(cur_t.value, ast.Attribute)
                    and isinstance(cur_t.value.value, ast.Name)
                    and (
                        (cur_t.value.value.id in os_aliases and cur_t.value.attr in ("environ", "environb"))
                        or (cur_t.value.value.id in sys_mod_aliases and cur_t.value.attr == "modules")
                    )
                ):
                    return True
                cur_t = cur_t.value
            return False

        direct_reason = ""
        mutates_mod = False
        callees: set[str] = set()
        stack: list[ast.AST] = list(body)
        while stack:
            cur = stack.pop()
            if isinstance(cur, ast.Global):
                mutates_mod = True
            elif isinstance(cur, ast.Import):
                if any(a.name == "subprocess" or a.name.startswith("subprocess.") for a in cur.names):
                    direct_reason = direct_reason or "subprocess"
            elif isinstance(cur, ast.ImportFrom):
                mod = cur.module or ""
                if (
                    mod == "subprocess"
                    or mod.startswith("subprocess.")
                    or any(a.name in _STATIC_SUBPROC_NAMES for a in cur.names)
                ):
                    direct_reason = direct_reason or "subprocess"
                elif mod == "os" and any(a.name == "system" for a in cur.names):
                    direct_reason = direct_reason or "os.system"
            elif isinstance(cur, ast.Name) and cur.id in _STATIC_SUBPROC_NAMES:
                direct_reason = direct_reason or "subprocess"
            elif isinstance(cur, ast.Attribute) and cur.attr in _STATIC_SUBPROC_NAMES:
                direct_reason = direct_reason or "subprocess"
            elif isinstance(cur, (ast.Assign, ast.AugAssign, ast.AnnAssign, ast.Delete)):
                tgts: list[ast.AST] = []
                if isinstance(cur, ast.Assign):
                    tgts.extend(cur.targets)
                elif isinstance(cur, ast.Delete):
                    tgts.extend(cur.targets)
                else:
                    tgts.append(cur.target)
                for tgt in tgts:
                    if _target_mutates_shared(tgt):
                        mutates_mod = True
            elif isinstance(cur, ast.Call):
                fn = cur.func
                if isinstance(fn, ast.Name):
                    if fn.id in sys_aliases:
                        direct_reason = direct_reason or "os.system"
                    else:
                        callees.add(fn.id)
                elif isinstance(fn, ast.Attribute):
                    if isinstance(fn.value, ast.Name):
                        if fn.value.id in os_aliases and fn.attr == "system":
                            direct_reason = direct_reason or "os.system"
                        elif fn.value.id in module_names and fn.attr in _MUTATING_METHODS:
                            mutates_mod = True
                        elif fn.value.id in ("self", "cls"):
                            callees.add(fn.attr)
                    elif fn.attr in _MUTATING_METHODS and (
                        _is_shared_cls_attr_expr(fn.value) or _target_mutates_shared(fn.value)
                    ):
                        mutates_mod = True
                    elif (
                        isinstance(fn.value, ast.Attribute)
                        and isinstance(fn.value.value, ast.Name)
                        and (
                            (fn.value.value.id in os_aliases and fn.value.attr in ("environ", "environb"))
                            or (fn.value.value.id in sys_mod_aliases and fn.value.attr == "modules")
                        )
                        and fn.attr in _MUTATING_METHODS
                    ):
                        mutates_mod = True
            if not isinstance(cur, ast.ClassDef):
                stack.extend(ast.iter_child_nodes(cur))
        return direct_reason, mutates_mod, callees

    defs_info: dict[str, tuple[str, bool, set[str], str | None]] = {}
    for node in tree.body:
        if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)):
            dr, mm, cal = _scan_body(node.body)
            defs_info[node.name] = (dr, mm, cal, None)
        elif isinstance(node, ast.ClassDef):
            for child in node.body:
                if isinstance(child, (ast.FunctionDef, ast.AsyncFunctionDef)):
                    is_static = any(
                        (isinstance(d, ast.Name) and d.id == "staticmethod")
                        or (isinstance(d, ast.Attribute) and d.attr == "staticmethod")
                        for d in child.decorator_list
                    )
                    is_cls_method = any(
                        (isinstance(d, ast.Name) and d.id == "classmethod")
                        or (isinstance(d, ast.Attribute) and d.attr == "classmethod")
                        for d in child.decorator_list
                    )
                    all_pos = list(child.args.posonlyargs) + list(child.args.args)
                    first_arg = None if (is_static or not all_pos) else all_pos[0].arg
                    dr, mm, cal = _scan_body(
                        child.body,
                        cls_name=node.name,
                        first_arg=first_arg,
                        is_cls_method=is_cls_method,
                    )
                    defs_info[f"{node.name}.{child.name}"] = (dr, mm, cal, node.name)

    bad: dict[str, str] = {k: dr for k, (dr, _, _, _) in defs_info.items() if dr}
    mut_keys: set[str] = {k for k, (_, mm, _, _) in defs_info.items() if mm}
    changed = True
    while changed:
        changed = False
        for k, (_, _, cal, cls_name) in defs_info.items():
            for c in cal:
                resolved = (
                    c
                    if c in defs_info
                    else (f"{cls_name}.{c}" if cls_name and f"{cls_name}.{c}" in defs_info else None)
                )
                if resolved is None:
                    continue
                if k not in bad and resolved in bad:
                    bad[k] = bad[resolved]
                    changed = True
                if k not in mut_keys and resolved in mut_keys:
                    mut_keys.add(k)
                    changed = True

    if mut_keys:
        result = ({}, False)
    else:
        result = (bad, True)
    _STATIC_NON_HERMETIC_CACHE[key] = result
    return result


def file_allows_partial_replay(file_path: str) -> bool:
    return _analyze_file_partial_safety(file_path)[1]


def find_static_non_hermetic_nodeids_with_reasons(
    file_path: str,
    all_items: Sequence[Any],
    indices: Sequence[int],
) -> tuple[set[str], list[str]]:
    """Return `(nodeids, reasons)` for items statically invoking subprocess or os.system."""
    bad_defs, allows_partial = _analyze_file_partial_safety(file_path)
    if not allows_partial or not bad_defs:
        return set(), []
    matched: set[str] = set()
    reasons: list[str] = []
    for idx in indices:
        it = all_items[idx]
        cls_obj = getattr(it, "cls", None)
        cls_name = cls_obj.__name__ if cls_obj is not None else None
        orig = getattr(it, "originalname", None) or str(getattr(it, "name", "")).split("[", 1)[0]
        if cls_name is not None and f"{cls_name}.{orig}" in bad_defs:
            matched.add(it.nodeid)
            _append_reason(reasons, bad_defs[f"{cls_name}.{orig}"])
        elif orig in bad_defs:
            matched.add(it.nodeid)
            _append_reason(reasons, bad_defs[orig])
    return matched, reasons


def find_static_non_hermetic_nodeids(
    file_path: str,
    all_items: Sequence[Any],
    indices: Sequence[int],
) -> set[str]:
    return find_static_non_hermetic_nodeids_with_reasons(file_path, all_items, indices)[0]


def _describe_disallowed_popen(args: tuple[Any, ...], kwargs: dict[str, Any], allow_pure_binaries: frozenset[str]) -> str:
    if kwargs.get("shell"):
        return "subprocess (shell=True)"
    raw_args = kwargs["args"] if "args" in kwargs else (args[0] if args else None)
    exe_kw = kwargs.get("executable")
    bin_raw = ""
    if exe_kw is not None and isinstance(exe_kw, (str, bytes, os.PathLike)):
        try:
            bin_raw = os.fsdecode(exe_kw)
        except Exception:
            bin_raw = ""
    elif isinstance(raw_args, (list, tuple)) and raw_args and isinstance(raw_args[0], (str, bytes, os.PathLike)):
        try:
            bin_raw = os.fsdecode(raw_args[0])
        except Exception:
            bin_raw = ""
    elif isinstance(raw_args, (str, bytes, os.PathLike)):
        try:
            bin_raw = os.fsdecode(raw_args).split(None, 1)[0]
        except Exception:
            bin_raw = ""
    base = os.path.basename(bin_raw).strip() if bin_raw else ""
    if not base:
        return "subprocess"
    low = base.lower()
    low_no_exe = low[:-4] if (os.name == "nt" and low.endswith(".exe")) else low
    if low in allow_pure_binaries or low_no_exe in allow_pure_binaries:
        return f"subprocess: {base} (disallowed args)"
    return f"subprocess: {base}"


class _WorkspaceFsMixin:
    root_real: str
    root_prefix: str
    root_prefix_cmp: str
    _venv_root_cache: dict[str, bool]
    _runner_call_cache: dict[tuple[str, str], int]
    _owner_file_cache: dict[str, tuple[bool, bool, str | None]]

    def _classify_owner_file(self, fname: str) -> tuple[bool, bool, str | None]:
        """Cached `(is_workspace_py, is_conftest, rel)` classification for a frame filename."""
        cached = self._owner_file_cache.get(fname)
        if cached is not None:
            return cached
        res: tuple[bool, bool, str | None] = (False, False, None)
        if fname and not fname.startswith("<"):
            pair = self._rel_if_workspace(fname)
            if pair is not None:
                _real, rel = pair
                if (
                    rel != "."
                    and rel.endswith(".py")
                    and not self._is_cache_or_pycache(rel)
                    and not self._is_inside_venv_or_pkg_metadata(rel)
                    and os.path.basename(rel) != "zygote_host.py"
                    and _path_cmp_key(_real) != _path_cmp_key(_THIS_FILE_REAL)
                ):
                    is_cf = rel == "conftest.py" or rel.endswith("/conftest.py")
                    res = (True, is_cf, rel)
        self._owner_file_cache[fname] = res
        return res

    def _symlink_chain_entries(self, file_arg: Any) -> list[dict[str, Any]]:
        if not isinstance(file_arg, (str, bytes, os.PathLike)):
            return []
        try:
            raw = os.fsdecode(file_arg)
        except Exception:
            return []
        if not raw:
            return []
        abs_p = os.path.normpath(os.path.abspath(raw))
        abs_cmp = _path_cmp_key(abs_p)
        rel: str | None = None
        if abs_cmp.startswith(self.root_prefix_cmp):
            rel = abs_p[len(self.root_prefix) :].replace("\\", "/")
        else:
            parent_real = _resolve_real_with_tail(os.path.dirname(abs_p))
            cand_abs = os.path.join(parent_real, os.path.basename(abs_p))
            cand_cmp = _path_cmp_key(cand_abs)
            if cand_cmp.startswith(self.root_prefix_cmp):
                rel = cand_abs[len(self.root_prefix) :].replace("\\", "/")
        if not rel or rel == ".":
            return []
        out: list[dict[str, Any]] = []
        cur = self.root_real
        cur_rel = ""
        for part in rel.split("/"):
            if not part or part == ".":
                continue
            cur = os.path.join(cur, part)
            cur_rel = f"{cur_rel}/{part}" if cur_rel else part
            if self._is_cache_or_pycache(cur_rel):
                break
            try:
                if _orig_islink(cur):
                    target = os.readlink(cur)
                    out.append(
                        {
                            "rel_path": cur_rel,
                            "size": 0,
                            "mtime_ns": 0,
                            "blake3": f"symlink:{target}",
                        }
                    )
            except OSError:
                break
        return out

    def _is_inside_venv_or_pkg_metadata(self, rel: str) -> bool:
        parts = rel.split("/")
        if any(
            p in (".tox", ".nox", "site-packages", "dist-packages", ".eggs")
            or p.endswith((".dist-info", ".egg-info"))
            for p in parts
        ):
            return True
        cur = self.root_real
        for part in parts[:-1]:
            cur = os.path.join(cur, part)
            cached = self._venv_root_cache.get(cur)
            if cached is None:
                cached = _orig_isfile(os.path.join(cur, "pyvenv.cfg"))
                self._venv_root_cache[cur] = cached
            if cached:
                return True
        return False

    def _is_cache_or_pycache(self, rel: str) -> bool:
        parts = rel.split("/")
        return any(p in (".ryjin_cache", ".pytest_cache", "__pycache__") for p in parts)

    def _is_incidental_py_stat_caller(self) -> bool:
        try:
            fr: Any = sys._getframe(2)
        except ValueError:
            return False
        depth = 0
        while fr is not None and depth < 32:
            fn = fr.f_code.co_filename or ""
            if fn == __file__:
                fr = fr.f_back
                depth += 1
                continue
            if self._classify_owner_file(fn)[0]:
                return False
            mod_name = str(fr.f_globals.get("__name__", "") or "")
            if mod_name.startswith((
                "_frozen_importlib",
                "importlib",
                "linecache",
                "traceback",
                "warnings",
                "tokenize",
                "inspect",
                "doctest",
                "zipimport",
            )):
                return True
            fr = fr.f_back
            depth += 1
        return False

    def _is_imported_module_file(self, real: str, rel: str) -> bool:
        tf = getattr(self, "test_file", None)
        if (tf and rel == tf) or rel == "conftest.py" or rel.endswith("/conftest.py"):
            return True
        mod_sig = (len(sys.modules), next(reversed(sys.modules), None))
        cached = getattr(self, "_imported_mod_files_cache", None)
        if cached is None or cached[0] != mod_sig:
            files: set[str] = set()
            prev = _in_hook()
            _REPLAY_TLS.in_hook = True
            try:
                for mod in list(sys.modules.values()):
                    mf = getattr(mod, "__file__", None)
                    if isinstance(mf, str) and mf and not mf.startswith("<"):
                        files.add(_path_cmp_key(_resolve_real_with_tail(mf)))
            finally:
                _REPLAY_TLS.in_hook = prev
            cached = (mod_sig, files)
            self._imported_mod_files_cache = cached
        return _path_cmp_key(real) in cached[1]

    def _rel_if_workspace(self, file_arg: Any) -> tuple[str, str] | None:
        if not isinstance(file_arg, (str, bytes, os.PathLike)):
            return None
        try:
            raw = os.fsdecode(file_arg)
        except Exception:
            return None
        if not raw:
            return None
        real = _resolve_real_with_tail(raw)
        real_cmp = _path_cmp_key(real)
        if real_cmp == _path_cmp_key(self.root_real):
            return real, "."
        if not real_cmp.startswith(self.root_prefix_cmp):
            return None
        rel = real[len(self.root_prefix) :].replace("\\", "/")
        return real, rel

    def _read_data_entry(self, raw_path: str, rel: str) -> dict[str, Any] | None:
        st = _ORIG_OS_STAT(raw_path)
        if stat.S_ISDIR(st.st_mode):
            return None
        if not stat.S_ISREG(st.st_mode):
            raise OSError("non-regular file")
        with _ORIG_BUILTIN_OPEN(raw_path, "rb") as f:
            digest = _hash_bytes(f.read())
        return {
            "rel_path": rel,
            "size": int(st.st_size),
            "mtime_ns": int(st.st_mtime_ns),
            "blake3": digest,
        }


class CollectionReplayTracker(_WorkspaceFsMixin):
    """Captures data files, directory listings, and stat probes read during pytest collection."""

    def __init__(self, root_real: str, cov_ctrl: Any = None, enable_cov: bool = False) -> None:
        self.root_real = _resolve_real_with_tail(root_real)
        self.root_prefix = self.root_real if self.root_real.endswith(os.sep) else self.root_real + os.sep
        self.root_prefix_cmp = _path_cmp_key(self.root_prefix)
        self.cov_ctrl = cov_ctrl
        self.enable_cov = bool(enable_cov)
        self._venv_root_cache: dict[str, bool] = {}
        self._runner_call_cache: dict[tuple[str, str], int] = {}
        self._owner_file_cache: dict[str, tuple[bool, bool, str | None]] = {}
        self.global_data_reads: dict[str, dict[str, Any]] = {}
        self.global_dir_reads: dict[str, dict[str, Any]] = {}
        self.module_data_reads: dict[str, dict[str, dict[str, Any]]] = {}
        self.module_dir_reads: dict[str, dict[str, dict[str, Any]]] = {}
        self.global_env_keys: set[str] = set()
        self.global_env_all = False
        self.module_env_keys: dict[str, set[str]] = {}
        self.module_env_all: set[str] = set()
        self.module_import_symbols: dict[str, set[tuple[str, str]]] = {}
        self._saved_hooks: dict[str, Any] | None = None

    def _find_owner(self) -> tuple[bool, str | None]:
        """Return `(is_global_or_none, owner_module_rel)` from the current call stack."""
        try:
            fr: Any = sys._getframe(2)
        except ValueError:
            return True, None
        innermost: str | None = None
        saw_conftest = False
        depth = 0
        while fr is not None and depth < 120:
            is_ws, is_cf, rel = self._classify_owner_file(fr.f_code.co_filename or "")
            if is_ws and rel is not None:
                if innermost is None:
                    innermost = rel
                if is_cf:
                    saw_conftest = True
            fr = fr.f_back
            depth += 1
        if innermost is None:
            return True, None
        if saw_conftest:
            return True, innermost
        return False, innermost

    def _record_data_entry(self, entry: dict[str, Any], has_owner: bool, owner_mod: str | None) -> None:
        if has_owner or owner_mod is None:
            _merge_data_read_into(self.global_data_reads, entry)
        else:
            _merge_data_read_into(self.module_data_reads.setdefault(owner_mod, {}), entry)
        lru_stack = _get_lru_stack()
        if lru_stack:
            _merge_data_read_into(lru_stack[-1].data_reads, entry)

    def _record_dir_entry(self, entry: dict[str, Any], has_owner: bool, owner_mod: str | None) -> None:
        if has_owner or owner_mod is None:
            self.global_dir_reads[entry["rel_path"]] = entry
        else:
            self.module_dir_reads.setdefault(owner_mod, {})[entry["rel_path"]] = entry
        lru_stack = _get_lru_stack()
        if lru_stack:
            lru_stack[-1].dir_reads[entry["rel_path"]] = entry

    def on_open(self, file_arg: Any, mode: Any, *, from_audit: bool = False) -> None:
        is_write = isinstance(mode, str) and any(ch in mode for ch in ("w", "a", "x", "+"))
        if is_write:
            return
        pair = self._rel_if_workspace(file_arg)
        if pair is None:
            return
        real, rel = pair
        if rel == "." or rel.endswith((".pyc", ".pyo")):
            return
        if self._is_cache_or_pycache(rel) or self._is_inside_venv_or_pkg_metadata(rel):
            return
        is_global, owner_mod = self._find_owner()
        for sym_entry in self._symlink_chain_entries(file_arg):
            self._record_data_entry(sym_entry, is_global, owner_mod)
        if is_global and owner_mod is None and rel.endswith(".py") and self._is_imported_module_file(real, rel):
            return
        try:
            entry = self._read_data_entry(real, rel)
            if entry is not None:
                self._record_data_entry(entry, is_global, owner_mod)
        except FileNotFoundError:
            self._record_data_entry(
                {"rel_path": rel, "size": 0, "mtime_ns": 0, "blake3": "missing"},
                is_global,
                owner_mod,
            )
        except OSError:
            pass

    def on_dir_read(self, dir_arg: Any, *, from_audit: bool = False) -> None:
        pair = self._rel_if_workspace(dir_arg)
        if pair is None:
            return
        real, rel = pair
        if rel != "." and (self._is_cache_or_pycache(rel) or self._is_inside_venv_or_pkg_metadata(rel)):
            return
        is_global, owner_mod = self._find_owner()
        if is_global and owner_mod is None:
            return
        entry = {"rel_path": rel, "listing_hash": compute_dir_listing_hash(real)}
        self._record_dir_entry(entry, is_global, owner_mod)

    def on_stat(self, file_arg: Any, st_res: Any, *, existence_only: bool = False) -> None:
        pair = self._rel_if_workspace(file_arg)
        if pair is None:
            return
        _real, rel = pair
        if rel == "." or rel.endswith((".pyc", ".pyo")):
            return
        if self._is_cache_or_pycache(rel) or self._is_inside_venv_or_pkg_metadata(rel):
            return
        is_global, owner_mod = self._find_owner()
        if is_global and owner_mod is None:
            return
        if st_res is None:
            digest = "missing"
            size = 0
            mtime_ns = 0
        elif stat.S_ISDIR(st_res.st_mode):
            digest = "stat:dir"
            size = 0
            mtime_ns = 0 if existence_only else int(st_res.st_mtime_ns)
        elif stat.S_ISREG(st_res.st_mode):
            if (
                rel.endswith(".py")
                and self._is_imported_module_file(_real, rel)
                and self._is_incidental_py_stat_caller()
            ):
                return
            digest = f"stat:file:{int(st_res.st_size)}"
            size = int(st_res.st_size)
            mtime_ns = int(st_res.st_mtime_ns)
        else:
            return
        self._record_data_entry(
            {"rel_path": rel, "size": size, "mtime_ns": mtime_ns, "blake3": digest},
            is_global,
            owner_mod,
        )

    def on_unresolvable_dir_fd(self) -> None:
        pass

    def on_env_key(self, key: str) -> None:
        is_global, owner_mod = self._find_owner()
        if is_global or owner_mod is None:
            self.global_env_keys.add(key)
        else:
            self.module_env_keys.setdefault(owner_mod, set()).add(key)
        lru_stack = _get_lru_stack()
        if lru_stack:
            lru_stack[-1].runtime_env_keys.add(key)

    def on_env_all(self) -> None:
        is_global, owner_mod = self._find_owner()
        if is_global or owner_mod is None:
            self.global_env_all = True
        else:
            self.module_env_all.add(owner_mod)
        lru_stack = _get_lru_stack()
        if lru_stack:
            lru_stack[-1].runtime_env_all = True

    def on_access(self, file_arg: Any, st_res: Any) -> None:
        sym_entries = self._symlink_chain_entries(file_arg)
        pair = self._rel_if_workspace(file_arg)
        if pair is None and not sym_entries:
            return
        is_global, owner_mod = self._find_owner()
        if is_global and owner_mod is None:
            return
        for sym_entry in sym_entries:
            self._record_data_entry(sym_entry, is_global, owner_mod)
        if pair is None:
            return
        _real, rel = pair
        if rel == "." or rel.endswith((".pyc", ".pyo")):
            return
        if self._is_cache_or_pycache(rel) or self._is_inside_venv_or_pkg_metadata(rel):
            return
        if st_res is None:
            entry = {"rel_path": rel, "size": 0, "mtime_ns": 0, "blake3": "missing"}
        else:
            mode_bits = int(st_res.st_mode) & 0o7777
            if stat.S_ISDIR(st_res.st_mode):
                entry = {"rel_path": rel, "size": 0, "mtime_ns": 0, "blake3": "stat:dir", "mode": mode_bits}
            elif stat.S_ISREG(st_res.st_mode):
                entry = {"rel_path": rel, "size": int(st_res.st_size), "mtime_ns": int(st_res.st_mtime_ns), "blake3": f"stat:file:{int(st_res.st_size)}", "mode": mode_bits}
            else:
                return
        self._record_data_entry(entry, is_global, owner_mod)

    def on_process_spawn(self, event: str) -> None:
        pass

    def on_code_attr_read(self, obj: Any, mode: str = "full") -> None:
        try:
            code = getattr(obj, "__code__", None)
        except Exception:
            return
        if not isinstance(code, types.CodeType):
            return
        is_ws, _is_cf, rel = self._classify_owner_file(code.co_filename or "")
        if not is_ws or rel is None or rel == "tests/data" or rel.startswith("tests/data/"):
            return
        qn = _norm_qualname(code)
        tag = f"extsig:{qn}" if mode == "extsig" else (f"sig:{qn}" if mode == "sig" else qn)
        _is_global, owner_mod = self._find_owner()
        self.module_import_symbols.setdefault(owner_mod or rel, set()).add((rel, f"__code__:{tag}"))
        lru_stack = _get_lru_stack()
        if lru_stack:
            lru_stack[-1].code_inspected_symbols.add((rel, tag))

    def note_line(self, rel: str, qn: str) -> None:
        _is_global, owner_mod = self._find_owner()
        self.module_import_symbols.setdefault(owner_mod or rel, set()).add((rel, f"__code__:line:{qn}"))
        lru_stack = _get_lru_stack()
        if lru_stack:
            lru_stack[-1].touched_modules.add(rel)
            lru_stack[-1].code_inspected_symbols.add((rel, f"line:{qn}"))

    def on_module_imported(self, mod_rel: str, dep: _LruDepSlice) -> None:
        if dep.touched_symbols:
            self.module_import_symbols.setdefault(mod_rel, set()).update(dep.touched_symbols)
        if dep.code_inspected_symbols:
            self.module_import_symbols.setdefault(mod_rel, set()).update(
                (r, f"__code__:{q}") for (r, q) in dep.code_inspected_symbols
            )
        if dep.data_reads or dep.dir_reads or dep.runtime_env_keys or dep.runtime_env_all:
            for dr in dep.data_reads:
                self._record_data_entry(dr, False, mod_rel)
            for dd in dep.dir_reads:
                self._record_dir_entry(dd, False, mod_rel)
            if dep.runtime_env_all:
                self.module_env_all.add(mod_rel)
            if dep.runtime_env_keys:
                self.module_env_keys.setdefault(mod_rel, set()).update(dep.runtime_env_keys)

    def absorb_lru_slice(self, dep: _LruDepSlice) -> None:
        if (
            not dep.data_reads
            and not dep.dir_reads
            and not dep.runtime_env_keys
            and not dep.runtime_env_all
        ):
            return
        is_global, owner_mod = self._find_owner()
        for dr in dep.data_reads:
            self._record_data_entry(dr, is_global, owner_mod)
        for dd in dep.dir_reads:
            self._record_dir_entry(dd, is_global, owner_mod)
        if dep.runtime_env_all:
            if is_global or owner_mod is None:
                self.global_env_all = True
            else:
                self.module_env_all.add(owner_mod)
        for k in dep.runtime_env_keys:
            if is_global or owner_mod is None:
                self.global_env_keys.add(k)
            else:
                self.module_env_keys.setdefault(owner_mod, set()).add(k)

    def __enter__(self) -> CollectionReplayTracker:
        self._saved_hooks = _install_fs_hooks(self)
        return self

    def __exit__(self, *_: Any) -> None:
        _restore_fs_hooks(self._saved_hooks)
        self._saved_hooks = None


class CapsuleReplayRecorder(_WorkspaceFsMixin):
    """Captures execution dependencies and coverage for one test-file capsule."""

    def __init__(
        self,
        root_real: str,
        test_file: str,
        cov_ctrl: Any,
        enable_cov: bool,
        cov_branch: bool,
        basetemp_real: str | None,
        import_cov: dict[str, set[int]] | None = None,
        import_branches: dict[str, set[tuple[int, int]]] | None = None,
        global_collection_symbols: set[tuple[str, str]] | None = None,
        classify_fn: Callable[[str | None], tuple[bool, bool, str]] | None = None,
        allow_pure_binaries: Sequence[str] = (),
        is_partial_slice: bool = False,
        excluded_live_nodes: Sequence[str] = (),
        excluded_live_reasons: Sequence[str] = (),
        isolated_fork_file: bool = False,
    ) -> None:
        self.root_real = _resolve_real_with_tail(root_real)
        self.root_prefix = self.root_real if self.root_real.endswith(os.sep) else self.root_real + os.sep
        self.root_prefix_cmp = _path_cmp_key(self.root_prefix)
        self.test_file = test_file
        self.cov_ctrl = cov_ctrl
        self.enable_cov = bool(enable_cov)
        self.cov_branch = bool(enable_cov and cov_branch)
        self.basetemp_real = _resolve_real_with_tail(basetemp_real) if basetemp_real else None
        self.basetemp_cmp = _path_cmp_key(self.basetemp_real) if self.basetemp_real else None
        self.basetemp_pre_cmp = (
            (self.basetemp_cmp if self.basetemp_cmp.endswith(os.sep) else self.basetemp_cmp + os.sep)
            if self.basetemp_cmp
            else None
        )
        self.import_cov = import_cov or {}
        self.import_branches = import_branches or {}
        self.global_collection_symbols = global_collection_symbols
        self._classify = classify_fn
        allowed_bins: set[str] = set()
        for raw_bin in allow_pure_binaries or ():
            if isinstance(raw_bin, str):
                base = os.path.basename(raw_bin.strip()).lower()
                if base:
                    allowed_bins.add(base)
                    if os.name == "nt" and base.endswith(".exe"):
                        allowed_bins.add(base[:-4])
        self.allow_pure_binaries: frozenset[str] = frozenset(allowed_bins)
        self.touched_symbols: set[tuple[str, str]] = set()
        self.code_inspected_symbols: set[tuple[str, str]] = set()
        self.touched_modules: set[str] = {test_file}
        self._isolated_fork_file = bool(isolated_fork_file)
        self._seen_code_ids: set[int] = set()
        self._seen_codes: list[types.CodeType] = []
        self.cap_cov: dict[str, set[int]] = {}
        self.cap_branches: dict[str, set[tuple[int, int]]] = {}
        self.data_reads: dict[str, dict[str, Any]] = {}
        self.dir_reads: dict[str, dict[str, Any]] = {}
        self.used_binaries: dict[str, dict[str, Any]] = {}
        self.runtime_env_keys: set[str] = set()
        self.runtime_env_all = False
        self.hermetic = True
        self.is_partial_slice = bool(is_partial_slice)
        self.excluded_live_nodes: set[str] = set(excluded_live_nodes or ())
        self.non_hermetic_nodes: set[str] = set()
        self.non_hermetic_reasons: list[str] = []
        for r in excluded_live_reasons or ():
            _append_reason(self.non_hermetic_reasons, r)
        self.file_poisoned = False
        self._current_nodeid: str | None = None
        self._current_thread_id: int | None = None
        self._attr_to_node = False
        self._paused = False
        self._paused_thread_id: int | None = None
        self._in_shared_fixture = False
        self._active_shared_fixture_label = ""
        self._saved_hooks: dict[str, Any] | None = None
        self._orig_popen: Any = None
        self._orig_os_system: Any = None
        self._orig_fdef_execute: Any = None
        self._orig_fdef_finish: Any = None
        self._fdef_cls: Any = None
        self._saved_cov_hits: Any = None
        self._saved_branch_arcs: Any = None
        self._saved_code_hits: Any = None
        self._saved_code_arcs: Any = None
        self._saved_bound_code_ids: Any = None
        self._saved_legacy_first_dst: Any = None
        self._saved_observer: Any = None
        self._venv_root_cache: dict[str, bool] = {}
        self._runner_call_cache: dict[tuple[str, str], int] = {}
        self._owner_file_cache: dict[str, tuple[bool, bool, str | None]] = {}
        self._absorbed_lru_slices: set[_LruDepSlice] = set()
        self._absorbed_sym_io_keys: set[tuple[Any, ...]] = set()
        self._inherited_data_read_rels: set[str] = set()
        self._saw_stateful_in_capsule = False
        self._seen_call_edges: set[tuple[int, int, int]] = set()
        self.module_import_symbols: dict[str, set[tuple[str, str]]] = {}

    def set_active_node(self, nodeid: str | None, *, attributable: bool = False) -> None:
        if self._paused and not self._in_shared_fixture:
            return
        self._current_nodeid = nodeid
        self._current_thread_id = threading.get_ident() if (nodeid and attributable) else None
        self._attr_to_node = bool(nodeid and attributable)

    def add_excluded_live_nodes(self, nodeids: Sequence[str], reasons: Sequence[str] = ()) -> None:
        if nodeids:
            self.excluded_live_nodes.update(nodeids)
        for r in reasons:
            _append_reason(self.non_hermetic_reasons, r)

    def _paused_for_this_thread(self) -> bool:
        return bool(
            self._paused
            and not self._in_shared_fixture
            and self._paused_thread_id == threading.get_ident()
        )

    def _record_capsule_data_read(
        self,
        entry: dict[str, Any],
        *,
        to_capsule: bool,
        lru_stack: list[_LruMissFrame],
    ) -> None:
        if to_capsule and not _merge_data_read_into(self.data_reads, entry):
            self.hermetic = False
            self.file_poisoned = True
            _append_reason(self.non_hermetic_reasons, f"conflicting file state: {entry['rel_path']}")
        if lru_stack and not _merge_data_read_into(lru_stack[-1].data_reads, entry):
            _append_reason(lru_stack[-1].non_hermetic_reasons, f"conflicting file state: {entry['rel_path']}")

    def _mark_non_hermetic(self, reason: str = "") -> None:
        eff_reason = reason
        if self._in_shared_fixture and self._active_shared_fixture_label:
            eff_reason = f"shared fixture ({self._active_shared_fixture_label}): {reason or 'non-hermetic side effect'}"
        lru_stack = _get_lru_stack()
        if lru_stack and eff_reason:
            _append_reason(lru_stack[-1].non_hermetic_reasons, eff_reason)
        if self._in_shared_fixture:
            self.hermetic = False
            self.file_poisoned = True
            _append_reason(self.non_hermetic_reasons, eff_reason)
            return
        if self._paused:
            if self._paused_thread_id != threading.get_ident():
                self.hermetic = False
                self.file_poisoned = True
                _append_reason(self.non_hermetic_reasons, eff_reason)
            return
        self.hermetic = False
        _append_reason(self.non_hermetic_reasons, eff_reason)
        if (
            self._attr_to_node
            and self._current_nodeid
            and self._current_thread_id == threading.get_ident()
        ):
            self.non_hermetic_nodes.add(self._current_nodeid)
        else:
            self.file_poisoned = True

    def pause(self) -> None:
        """Suspend per-item recording during a live item while keeping shared-fixture audits active."""
        if self._paused:
            return
        self._paused = True
        self._paused_thread_id = threading.get_ident()
        self._current_nodeid = None
        self._attr_to_node = False
        if self.cov_ctrl is not None:
            if self.enable_cov and self._saved_cov_hits is not None:
                for rel, lines in self.cap_cov.items():
                    self._saved_cov_hits.setdefault(rel, set()).update(lines)
                for rel, arcs in self.cap_branches.items():
                    self._saved_branch_arcs.setdefault(rel, set()).update(arcs)
                self.cov_ctrl.cov_hits = self._saved_cov_hits
                self.cov_ctrl.branch_arcs = self._saved_branch_arcs
                self.cov_ctrl._code_hit_sets = self._saved_code_hits
                self.cov_ctrl._code_arc_sets = self._saved_code_arcs
                self.cov_ctrl._bound_code_ids = self._saved_bound_code_ids
                if self._saved_legacy_first_dst is not None:
                    self.cov_ctrl._legacy_first_dst = self._saved_legacy_first_dst
            # Keep _on_code_start active so @lru_cache misses executed while paused retain callee deps.
            self.cov_ctrl._replay_observer = self._on_code_start

    def resume(self) -> None:
        """Resume per-item recording after a live item completes."""
        if not self._paused:
            return
        self._paused = False
        self._paused_thread_id = None
        self._seen_codes.clear()
        self._seen_code_ids.clear()
        if self.cov_ctrl is not None:
            if self.enable_cov and self._saved_cov_hits is not None:
                self.cov_ctrl.cov_hits = self.cap_cov
                self.cov_ctrl.branch_arcs = self.cap_branches
                self.cov_ctrl._code_hit_sets = {}
                self.cov_ctrl._code_arc_sets = {}
                self.cov_ctrl._bound_code_ids = set()
                if self._saved_legacy_first_dst is not None:
                    self.cov_ctrl._legacy_first_dst = {}
            self.cov_ctrl._replay_observer = self._on_code_start
            mon = getattr(self.cov_ctrl, "_mon", None)
            if mon is not None:
                try:
                    mon.restart_events()
                except Exception:
                    pass

    def _is_inside_writable_temp(self, real: str) -> bool:
        real_cmp = _path_cmp_key(real)
        if self.basetemp_cmp and self.basetemp_pre_cmp:
            if real_cmp == self.basetemp_cmp or real_cmp.startswith(self.basetemp_pre_cmp):
                return True
        if not real_cmp.startswith(self.root_prefix_cmp):
            return False
        rel = real[len(self.root_prefix) :].replace("\\", "/")
        return self._is_cache_or_pycache(rel)

    def _bin_name_allowed(self, name: str) -> bool:
        low = os.path.basename(name).lower()
        if not low:
            return False
        if low in self.allow_pure_binaries:
            return True
        if os.name == "nt" and low.endswith(".exe") and low[:-4] in self.allow_pure_binaries:
            return True
        return False

    def _audit_allowed_popen(self, args: tuple[Any, ...], kwargs: dict[str, Any]) -> bool:
        if not self.allow_pure_binaries or kwargs.get("shell") or len(args) > 2:
            return False
        raw_args = kwargs["args"] if "args" in kwargs else (args[0] if args else None)
        if not isinstance(raw_args, (list, tuple)) or not raw_args:
            return False
        argv_strs: list[str] = []
        for tok in raw_args:
            if not isinstance(tok, (str, bytes, os.PathLike)):
                return False
            try:
                argv_strs.append(os.fsdecode(tok))
            except Exception:
                return False
        if not argv_strs[0] or not self._bin_name_allowed(argv_strs[0]):
            return False

        exec_kw = kwargs.get("executable")
        if exec_kw is not None:
            if not isinstance(exec_kw, (str, bytes, os.PathLike)):
                return False
            try:
                exe_raw = os.fsdecode(exec_kw)
            except Exception:
                return False
            if not exe_raw or not self._bin_name_allowed(exe_raw):
                return False
        else:
            exe_raw = argv_strs[0]

        cwd_kw = kwargs.get("cwd")
        cwd_base: str | None = None
        if cwd_kw is not None:
            if not isinstance(cwd_kw, (str, bytes, os.PathLike)):
                return False
            try:
                cwd_base = _resolve_real_with_tail(os.fsdecode(cwd_kw))
            except Exception:
                return False

        def _resolve_arg_path(path_str: str) -> str:
            if cwd_base is not None and not os.path.isabs(path_str):
                return _resolve_real_with_tail(os.path.join(cwd_base, path_str))
            return _resolve_real_with_tail(path_str)

        search_path: str | None = None
        env_kw = kwargs.get("env")
        if isinstance(env_kw, dict):
            raw_path = env_kw.get("PATH")
            if raw_path is None and os.name == "nt":
                for ek, ev in env_kw.items():
                    if isinstance(ek, str) and ek.upper() == "PATH":
                        raw_path = ev
                        break
            if raw_path is not None:
                try:
                    search_path = os.fsdecode(raw_path)
                except Exception:
                    return False

        has_sep = os.sep in exe_raw or (bool(os.altsep) and os.altsep in exe_raw)
        if has_sep:
            exe_cand = _resolve_arg_path(exe_raw)
            if not _orig_isfile(exe_cand):
                return False
        else:
            found = shutil.which(exe_raw, path=search_path)
            if not found:
                return False
            exe_cand = _resolve_real_with_tail(found)
        exe_real = _resolve_real_with_tail(exe_cand)
        if not self._bin_name_allowed(exe_real):
            return False

        def _looks_like_disallowed_path(val: str) -> bool:
            if not val:
                return False
            if (
                os.sep in val
                or (bool(os.altsep) and os.altsep in val)
                or "/" in val
                or "\\" in val
                or val in (".", "..")
            ):
                return not self._is_inside_writable_temp(_resolve_arg_path(val))
            real_v = _resolve_arg_path(val)
            if _path_cmp_key(real_v).startswith(self.root_prefix_cmp) and _orig_lexists(real_v):
                return not self._is_inside_writable_temp(real_v)
            return False

        def _audit_config_path(cfg_raw: str) -> bool:
            if not cfg_raw:
                return False
            cfg_real = _resolve_arg_path(cfg_raw)
            try:
                st_cfg = _ORIG_OS_STAT(cfg_real)
            except OSError:
                return False
            if not stat.S_ISREG(st_cfg.st_mode):
                return False
            if _path_cmp_key(cfg_real).startswith(self.root_prefix_cmp):
                prev_h = self.hermetic
                self.on_open(cfg_real, "r", from_audit=False)
                if not self.hermetic and prev_h:
                    return False
                if not self._is_inside_writable_temp(cfg_real):
                    rel_cfg = cfg_real[len(self.root_prefix) :].replace("\\", "/")
                    if rel_cfg not in self.data_reads:
                        return False
            else:
                return False
            return True

        def _audit_stdin_filename(fname_raw: str) -> bool:
            if not fname_raw:
                return True
            target_real = _resolve_arg_path(fname_raw)
            if not _path_cmp_key(target_real).startswith(self.root_prefix_cmp):
                return self._is_inside_writable_temp(target_real)
            cur = os.path.dirname(target_real)
            while True:
                cur_cmp = _path_cmp_key(cur)
                if cur_cmp == _path_cmp_key(self.root_real) or not cur_cmp.startswith(self.root_prefix_cmp):
                    break
                for cfg_name in ("ruff.toml", ".ruff.toml", "pyproject.toml"):
                    cand = os.path.join(cur, cfg_name)
                    if _orig_isfile(cand):
                        prev_h = self.hermetic
                        self.on_open(cand, "r", from_audit=False)
                        if not self.hermetic and prev_h:
                            return False
                parent = os.path.dirname(cur)
                if parent == cur:
                    break
                cur = parent
            return True

        rest = argv_strs[1:]
        has_stdin_dash = "-" in rest
        has_writable_temp_target = False
        needs_explicit_target = False
        is_info_query = False
        after_ddash = False
        i = 0
        while i < len(rest):
            tok = rest[i]
            if after_ddash:
                if tok != "-":
                    if not self._is_inside_writable_temp(_resolve_arg_path(tok)):
                        return False
                    has_writable_temp_target = True
                i += 1
                continue
            if tok == "--":
                after_ddash = True
                i += 1
                continue
            if tok == "-":
                i += 1
                continue
            if i == 0 and tok in _PURE_BIN_SUBCOMMANDS:
                if tok in ("format", "check"):
                    needs_explicit_target = True
                else:
                    is_info_query = True
                i += 1
                continue
            if tok in ("--version", "-V", "--help", "-h"):
                is_info_query = True
                i += 1
                continue
            if tok == "--stdin-filename":
                if not has_stdin_dash or i + 1 >= len(rest) or not _audit_stdin_filename(rest[i + 1]):
                    return False
                i += 2
                continue
            if tok.startswith("--stdin-filename="):
                if not has_stdin_dash or not _audit_stdin_filename(tok.split("=", 1)[1]):
                    return False
                i += 1
                continue
            if tok == "--config":
                if i + 1 >= len(rest) or not _audit_config_path(rest[i + 1]):
                    return False
                i += 2
                continue
            if tok.startswith("--config="):
                if not _audit_config_path(tok.split("=", 1)[1]):
                    return False
                i += 1
                continue
            if tok.startswith("-"):
                if "=" in tok:
                    flag_name, flag_val = tok.split("=", 1)
                    if flag_name in _PURE_BIN_PATH_WRITE_FLAGS:
                        if not self._is_inside_writable_temp(_resolve_arg_path(flag_val)):
                            return False
                    elif _looks_like_disallowed_path(flag_val):
                        return False
                    i += 1
                    continue
                if tok.startswith("-o") and not tok.startswith("--") and len(tok) > 2:
                    if not self._is_inside_writable_temp(_resolve_arg_path(tok[2:])):
                        return False
                    i += 1
                    continue
                if tok in _PURE_BIN_PATH_WRITE_FLAGS:
                    if i + 1 >= len(rest) or not self._is_inside_writable_temp(_resolve_arg_path(rest[i + 1])):
                        return False
                    i += 2
                    continue
                if tok in _PURE_BIN_SCALAR_VALUE_FLAGS:
                    if i + 1 >= len(rest) or _looks_like_disallowed_path(rest[i + 1]):
                        return False
                    i += 2
                    continue
                i += 1
                continue
            if not self._is_inside_writable_temp(_resolve_arg_path(tok)):
                return False
            has_writable_temp_target = True
            i += 1

        if needs_explicit_target and not is_info_query and not has_stdin_dash and not has_writable_temp_target:
            return False

        try:
            st = _ORIG_OS_STAT(exe_real)
            if not stat.S_ISREG(st.st_mode):
                return False
            size = int(st.st_size)
            mtime_ns = int(st.st_mtime_ns)
            cache_key = (exe_real, size, mtime_ns)
            digest = _BINARY_HASH_CACHE.get(cache_key)
            if digest is None:
                with _ORIG_BUILTIN_OPEN(exe_real, "rb") as fh:
                    digest = _hash_bytes(fh.read())
                _BINARY_HASH_CACHE[cache_key] = digest
        except OSError:
            return False

        entry = {
            "path": exe_real,
            "size": size,
            "mtime_ns": mtime_ns,
            "blake3": digest,
        }
        if not self._paused_for_this_thread():
            self.used_binaries[exe_real] = entry
        lru_stack = _get_lru_stack()
        if lru_stack:
            lru_stack[-1].used_binaries[exe_real] = entry
        return True

    def _record_symbol_io(
        self,
        *,
        data_entry: dict[str, Any] | None = None,
        dir_entry: dict[str, Any] | None = None,
        env_key: str | None = None,
        env_all: bool = False,
    ) -> None:
        """Attribute I/O to active non-test workspace functions so dict/global caches propagate."""
        if self._isolated_fork_file and not self._paused_for_this_thread() and not _get_lru_stack():
            return
        try:
            fr: Any = sys._getframe(2)
        except ValueError:
            return
        depth = 0
        while fr is not None and depth < 16:
            is_ws, _is_cf, rel = self._classify_owner_file(fr.f_code.co_filename or "")
            if is_ws and rel is not None:
                if rel == self.test_file:
                    break
                qn, kind = _get_code_replay_meta(fr.f_code)
                if qn and (kind != 0 or _code_uses_load_global(fr.f_code)):
                    eff_kind = kind if kind != 0 else 3
                    key = _frame_state_key(fr, fr.f_code, rel, qn, eff_kind)
                    if key is not None:
                        _WORKER_STATEFUL_QNS.add((rel, qn))
                        bucket = _get_or_create_io_bucket(key)
                        if data_entry is not None:
                            _merge_data_read_into(bucket["data"], data_entry)
                        if dir_entry is not None:
                            bucket["dirs"][dir_entry["rel_path"]] = dir_entry
                        if env_key is not None:
                            bucket["env_keys"].add(env_key)
                        if env_all:
                            bucket["env_all"] = True
            fr = fr.f_back
            depth += 1

    def on_open(self, file_arg: Any, mode: Any, *, from_audit: bool = False) -> None:
        is_write = isinstance(mode, str) and any(ch in mode for ch in ("w", "a", "x", "+"))
        paused_here = self._paused_for_this_thread()
        lru_stack = _get_lru_stack()
        if not is_write and paused_here and not lru_stack:
            return
        if not is_write:
            for sym_entry in self._symlink_chain_entries(file_arg):
                self._record_capsule_data_read(sym_entry, to_capsule=not paused_here, lru_stack=lru_stack)
                if not lru_stack:
                    self._record_symbol_io(data_entry=sym_entry)
        pair = self._rel_if_workspace(file_arg)
        if pair is None:
            return
        real, rel = pair
        if is_write:
            if not self._is_inside_writable_temp(real):
                self._mark_non_hermetic(f"workspace write: {rel}")
            return
        if rel == "." or rel.endswith((".pyc", ".pyo")):
            return
        if self._is_inside_writable_temp(real) or self._is_inside_venv_or_pkg_metadata(rel):
            return
        existing = (
            None
            if (paused_here or rel in self._inherited_data_read_rels)
            else self.data_reads.get(rel)
        )
        if existing is not None and not str(existing["blake3"]).startswith("stat:"):
            if lru_stack:
                self._record_capsule_data_read(existing, to_capsule=False, lru_stack=lru_stack)
            else:
                self._record_symbol_io(data_entry=existing)
            return
        try:
            entry = self._read_data_entry(real, rel)
            if entry is None:
                return
            self._record_capsule_data_read(entry, to_capsule=not paused_here, lru_stack=lru_stack)
            if not paused_here:
                self._inherited_data_read_rels.discard(rel)
            if not lru_stack:
                self._record_symbol_io(data_entry=entry)
        except FileNotFoundError:
            entry = {"rel_path": rel, "size": 0, "mtime_ns": 0, "blake3": "missing"}
            self._record_capsule_data_read(entry, to_capsule=not paused_here, lru_stack=lru_stack)
            if not paused_here:
                self._inherited_data_read_rels.discard(rel)
            if not lru_stack:
                self._record_symbol_io(data_entry=entry)
        except OSError:
            if not paused_here:
                self._mark_non_hermetic(f"unreadable workspace path: {rel}")
            elif lru_stack:
                _append_reason(lru_stack[-1].non_hermetic_reasons, f"unreadable workspace path: {rel}")

    def on_dir_read(self, dir_arg: Any, *, from_audit: bool = False) -> None:
        paused_here = self._paused_for_this_thread()
        lru_stack = _get_lru_stack()
        if paused_here and not lru_stack:
            return
        for sym_entry in self._symlink_chain_entries(dir_arg):
            self._record_capsule_data_read(sym_entry, to_capsule=not paused_here, lru_stack=lru_stack)
            if not lru_stack:
                self._record_symbol_io(data_entry=sym_entry)
        pair = self._rel_if_workspace(dir_arg)
        if pair is None:
            return
        real, rel = pair
        if rel != "." and (self._is_inside_writable_temp(real) or self._is_inside_venv_or_pkg_metadata(rel)):
            return
        entry = {"rel_path": rel, "listing_hash": compute_dir_listing_hash(real)}
        if not paused_here:
            self.dir_reads[rel] = entry
        if lru_stack:
            lru_stack[-1].dir_reads[rel] = entry
        else:
            self._record_symbol_io(dir_entry=entry)

    def on_stat(self, file_arg: Any, st_res: Any, *, existence_only: bool = False) -> None:
        paused_here = self._paused_for_this_thread()
        lru_stack = _get_lru_stack()
        if paused_here and not lru_stack:
            return
        for sym_entry in self._symlink_chain_entries(file_arg):
            self._record_capsule_data_read(sym_entry, to_capsule=not paused_here, lru_stack=lru_stack)
        pair = self._rel_if_workspace(file_arg)
        if pair is None:
            return
        real, rel = pair
        if rel == "." or rel.endswith((".pyc", ".pyo")):
            return
        if self._is_inside_writable_temp(real) or self._is_inside_venv_or_pkg_metadata(rel):
            return
        if st_res is None:
            entry = {"rel_path": rel, "size": 0, "mtime_ns": 0, "blake3": "missing"}
        elif stat.S_ISDIR(st_res.st_mode):
            entry = {
                "rel_path": rel,
                "size": 0,
                "mtime_ns": 0 if existence_only else int(st_res.st_mtime_ns),
                "blake3": "stat:dir",
            }
        elif stat.S_ISREG(st_res.st_mode):
            if (
                rel.endswith(".py")
                and self._is_imported_module_file(real, rel)
                and self._is_incidental_py_stat_caller()
            ):
                return
            entry = {
                "rel_path": rel,
                "size": int(st_res.st_size),
                "mtime_ns": int(st_res.st_mtime_ns),
                "blake3": f"stat:file:{int(st_res.st_size)}",
            }
        else:
            return
        self._record_capsule_data_read(entry, to_capsule=not paused_here, lru_stack=lru_stack)
        if not lru_stack:
            self._record_symbol_io(data_entry=entry)

    def on_access(self, file_arg: Any, st_res: Any) -> None:
        paused_here = self._paused_for_this_thread()
        lru_stack = _get_lru_stack()
        if paused_here and not lru_stack:
            return
        for sym_entry in self._symlink_chain_entries(file_arg):
            self._record_capsule_data_read(sym_entry, to_capsule=not paused_here, lru_stack=lru_stack)
        pair = self._rel_if_workspace(file_arg)
        if pair is None:
            return
        real, rel = pair
        if rel == "." or rel.endswith((".pyc", ".pyo")):
            return
        if self._is_inside_writable_temp(real) or self._is_inside_venv_or_pkg_metadata(rel):
            return
        if st_res is None:
            entry: dict[str, Any] = {"rel_path": rel, "size": 0, "mtime_ns": 0, "blake3": "missing"}
        else:
            mode_bits = int(st_res.st_mode) & 0o7777
            if stat.S_ISDIR(st_res.st_mode):
                entry = {"rel_path": rel, "size": 0, "mtime_ns": 0, "blake3": "stat:dir", "mode": mode_bits}
            elif stat.S_ISREG(st_res.st_mode):
                entry = {"rel_path": rel, "size": int(st_res.st_size), "mtime_ns": int(st_res.st_mtime_ns), "blake3": f"stat:file:{int(st_res.st_size)}", "mode": mode_bits}
            else:
                return
        self._record_capsule_data_read(entry, to_capsule=not paused_here, lru_stack=lru_stack)
        if not lru_stack:
            self._record_symbol_io(data_entry=entry)

    def on_process_spawn(self, event: str) -> None:
        self._mark_non_hermetic(f"subprocess / multiprocessing ({event})")

    def on_code_attr_read(self, obj: Any, mode: str = "full") -> None:
        paused_here = self._paused_for_this_thread()
        lru_stack = _get_lru_stack()
        if paused_here and not lru_stack:
            return
        try:
            code = getattr(obj, "__code__", None)
        except Exception:
            return
        if not isinstance(code, types.CodeType):
            return
        is_ws, _is_cf, rel = self._classify_owner_file(code.co_filename or "")
        if not is_ws or rel is None or rel == "tests/data" or rel.startswith("tests/data/"):
            return
        qn = _norm_qualname(code)
        sym = (rel, qn)
        tag = f"extsig:{qn}" if mode == "extsig" else (f"sig:{qn}" if mode == "sig" else qn)
        tagged = (rel, tag)
        if not paused_here:
            self.touched_modules.add(rel)
            self.code_inspected_symbols.add(tagged)
            if qn:
                self.touched_symbols.add(sym)
        if lru_stack:
            top = lru_stack[-1]
            top.touched_modules.add(rel)
            top.code_inspected_symbols.add(tagged)
            if qn:
                top.touched_symbols.add(sym)

    def note_line(self, rel: str, qn: str) -> None:
        paused_here = self._paused_for_this_thread()
        lru_stack = _get_lru_stack()
        if paused_here and not lru_stack:
            return
        if not paused_here:
            self.touched_modules.add(rel)
            self.code_inspected_symbols.add((rel, f"line:{qn}"))
        if lru_stack:
            top = lru_stack[-1]
            top.touched_modules.add(rel)
            top.code_inspected_symbols.add((rel, f"line:{qn}"))

    def on_module_imported(self, mod_rel: str, dep: _LruDepSlice) -> None:
        if dep.touched_symbols:
            self.module_import_symbols.setdefault(mod_rel, set()).update(dep.touched_symbols)
        if dep.code_inspected_symbols:
            self.module_import_symbols.setdefault(mod_rel, set()).update(
                (r, f"__code__:{q}") for (r, q) in dep.code_inspected_symbols
            )
        self.absorb_lru_slice(dep)

    def on_env_key(self, key: str) -> None:
        paused_here = self._paused_for_this_thread()
        lru_stack = _get_lru_stack()
        if not paused_here:
            self.runtime_env_keys.add(key)
        if lru_stack:
            lru_stack[-1].runtime_env_keys.add(key)
        else:
            self._record_symbol_io(env_key=key)

    def on_env_all(self) -> None:
        paused_here = self._paused_for_this_thread()
        lru_stack = _get_lru_stack()
        if not paused_here:
            self.runtime_env_all = True
        if lru_stack:
            lru_stack[-1].runtime_env_all = True
        else:
            self._record_symbol_io(env_all=True)

    def on_unresolvable_dir_fd(self) -> None:
        self._mark_non_hermetic("os.open (relative dir_fd)")

    def absorb_lru_slice(self, dep: _LruDepSlice) -> None:
        if self._paused_for_this_thread():
            return
        for r in dep.non_hermetic_reasons:
            self._mark_non_hermetic(r)
        if dep in self._absorbed_lru_slices:
            return
        self._absorbed_lru_slices.add(dep)
        self.touched_symbols.update(dep.touched_symbols)
        self.code_inspected_symbols.update(dep.code_inspected_symbols)
        self.touched_modules.update(dep.touched_modules)
        for dr in dep.data_reads:
            self._record_capsule_data_read(dr, to_capsule=True, lru_stack=[])
        for dd in dep.dir_reads:
            self.dir_reads[dd["rel_path"]] = dd
        for ub in dep.used_binaries:
            self.used_binaries[ub["path"]] = ub
        self.runtime_env_keys.update(dep.runtime_env_keys)
        if dep.runtime_env_all:
            self.runtime_env_all = True
        if self.enable_cov:
            for k, lines in dep.cov_lines:
                self.cap_cov.setdefault(k, set()).update(lines)
            if self.cov_branch:
                for k, arcs in dep.branch_arcs:
                    self.cap_branches.setdefault(k, set()).update(arcs)

    def _absorb_state_bucket(self, key: tuple[Any, ...], lru_stack: list[_LruMissFrame]) -> None:
        if key not in _WORKER_SYMBOL_IO or key in self._absorbed_sym_io_keys:
            return
        self._absorbed_sym_io_keys.add(key)
        bucket = _WORKER_SYMBOL_IO[key]
        for dr in bucket["data"].values():
            rel_p = dr["rel_path"]
            was_present = rel_p in self.data_reads
            self._record_capsule_data_read(dr, to_capsule=True, lru_stack=lru_stack)
            if not was_present and rel_p in self.data_reads:
                self._inherited_data_read_rels.add(rel_p)
        for dd in bucket["dirs"].values():
            self.dir_reads[dd["rel_path"]] = dd
            if lru_stack:
                lru_stack[-1].dir_reads[dd["rel_path"]] = dd
        if bucket["env_keys"]:
            self.runtime_env_keys.update(bucket["env_keys"])
            if lru_stack:
                lru_stack[-1].runtime_env_keys.update(bucket["env_keys"])
        if bucket["env_all"]:
            self.runtime_env_all = True
            if lru_stack:
                lru_stack[-1].runtime_env_all = True
        if bucket["modules"]:
            self.touched_modules.update(bucket["modules"])
            if lru_stack:
                lru_stack[-1].touched_modules.update(bucket["modules"])
        if bucket["symbols"]:
            self.touched_symbols.update(bucket["symbols"])
            if lru_stack:
                lru_stack[-1].touched_symbols.update(bucket["symbols"])

    def _on_code_start(self, code: types.CodeType, rel: str) -> bool:
        if not rel:
            return False
        paused_here = self._paused_for_this_thread()
        lru_stack = _get_lru_stack()
        if paused_here and not lru_stack:
            return False
        if not rel.endswith(".py") or rel == "tests/data" or rel.startswith("tests/data/"):
            self.on_open(os.path.join(self.root_real, rel), "r", from_audit=False)
            return False
        has_f_lineno = "f_lineno" in code.co_names or "f_lineno" in code.co_consts
        if has_f_lineno:
            fr_l: Any = _find_frame_for_code(code)
            seen_fr_ids: set[int] = set()
            pending_frames: list[Any] = []
            if fr_l is not None:
                pending_frames.append(fr_l)
                try:
                    for val_l in list(fr_l.f_locals.values()):
                        if isinstance(val_l, types.FrameType):
                            pending_frames.append(val_l)
                        else:
                            for _fa in ("gi_frame", "cr_frame", "ag_frame", "tb_frame"):
                                try:
                                    _sub_fr = getattr(val_l, _fa, None)
                                except Exception:
                                    _sub_fr = None
                                if isinstance(_sub_fr, types.FrameType):
                                    pending_frames.append(_sub_fr)
                except Exception:
                    pass
            while pending_frames:
                cur_fl = pending_frames.pop()
                depth_l = 0
                while cur_fl is not None and depth_l < 64:
                    fid_l = id(cur_fl)
                    if fid_l in seen_fr_ids:
                        break
                    seen_fr_ids.add(fid_l)
                    is_ws_l, _is_cf_l, r2 = self._classify_owner_file(cur_fl.f_code.co_filename or "")
                    if is_ws_l and r2 is not None and r2.endswith(".py"):
                        self.note_line(r2, _norm_qualname(cur_fl.f_code) or "<module>")
                    cur_fl = cur_fl.f_back
                    depth_l += 1
        if not has_f_lineno and self._isolated_fork_file and not paused_here and not lru_stack:
            cid = id(code)
            if cid in self._seen_code_ids:
                return True
            self._seen_code_ids.add(cid)
            self._seen_codes.append(code)
            qn = _norm_qualname(code)
            self.touched_modules.add(rel)
            if qn:
                self.touched_symbols.add((rel, qn))
            return True
        qn, kind = _get_code_replay_meta(code)
        if not paused_here:
            self.touched_modules.add(rel)
            if qn:
                self.touched_symbols.add((rel, qn))
            if kind != 0 or (rel, qn) in _WORKER_STATEFUL_QNS:
                eff_kind = kind if kind != 0 else 3
                self._saw_stateful_in_capsule = True
                if eff_kind == 3:
                    self._absorb_state_bucket((rel, qn, 0), lru_stack)
                elif (rel, qn) in _WORKER_STATEFUL_QNS:
                    cur_fr = _find_frame_for_code(code)
                    if cur_fr is not None:
                        skey = _frame_state_key(cur_fr, code, rel, qn, eff_kind)
                        if skey is not None:
                            self._absorb_state_bucket(skey, lru_stack)
            if self._saw_stateful_in_capsule and qn:
                cur_fr = _find_frame_for_code(code)
                caller_fr = cur_fr.f_back if cur_fr is not None else None
                c_code = caller_fr.f_code if caller_fr is not None else None
                c_first = (
                    id(caller_fr.f_locals.get(c_code.co_varnames[0]))
                    if (caller_fr is not None and c_code is not None and c_code.co_varnames)
                    else 0
                )
                edge = (id(code), id(c_code) if c_code is not None else 0, c_first)
                if caller_fr is not None and edge not in self._seen_call_edges:
                    self._seen_call_edges.add(edge)
                    fr: Any = caller_fr
                    depth = 0
                    saw_mut_anc = False
                    while fr is not None and depth < 16:
                        is_ws, _is_cf, anc_rel = self._classify_owner_file(fr.f_code.co_filename or "")
                        if is_ws and anc_rel is not None:
                            if anc_rel == self.test_file:
                                break
                            anc_qn, anc_kind = _get_code_replay_meta(fr.f_code)
                            if anc_qn and (anc_kind != 0 or (saw_mut_anc and _code_uses_load_global(fr.f_code))):
                                if anc_kind != 0:
                                    saw_mut_anc = True
                                eff_anc_kind = anc_kind if anc_kind != 0 else 3
                                skey = _frame_state_key(fr, fr.f_code, anc_rel, anc_qn, eff_anc_kind)
                                if skey is not None:
                                    _WORKER_STATEFUL_QNS.add((anc_rel, anc_qn))
                                    b = _get_or_create_io_bucket(skey)
                                    b["modules"].add(rel)
                                    b["symbols"].add((rel, qn))
                        fr = fr.f_back
                        depth += 1
        if lru_stack:
            top = lru_stack[-1]
            top.touched_modules.add(rel)
            if qn:
                top.touched_symbols.add((rel, qn))
        return False

    def __enter__(self) -> CapsuleReplayRecorder:
        self._saved_hooks = _install_fs_hooks(self)
        self._orig_popen = subprocess.Popen
        self._orig_os_system = os.system
        orig_popen = self._orig_popen
        orig_system = self._orig_os_system
        rec_self = self

        class _HermeticGuardPopen(orig_popen):  # type: ignore[misc,valid-type]
            def __init__(self, *args: Any, **kwargs: Any) -> None:
                prev = _in_hook()
                _REPLAY_TLS.in_hook = True
                try:
                    allowed = rec_self._audit_allowed_popen(args, kwargs)
                finally:
                    _REPLAY_TLS.in_hook = prev
                if not allowed:
                    rec_self._mark_non_hermetic(
                        _describe_disallowed_popen(args, kwargs, rec_self.allow_pure_binaries)
                    )
                prev_allowed = getattr(_REPLAY_TLS, "in_allowed_popen", False)
                if allowed:
                    _REPLAY_TLS.in_allowed_popen = True
                try:
                    super().__init__(*args, **kwargs)
                finally:
                    _REPLAY_TLS.in_allowed_popen = prev_allowed

        def _wrap_system(cmd: Any) -> int:
            rec_self._mark_non_hermetic("os.system")
            return orig_system(cmd)

        subprocess.Popen = _HermeticGuardPopen  # type: ignore[misc]
        os.system = _wrap_system  # type: ignore[assignment]

        try:
            import _pytest.fixtures as _pt_fixtures  # type: ignore[import-not-found]

            fdef_cls = getattr(_pt_fixtures, "FixtureDef", None)
            if fdef_cls is not None and hasattr(fdef_cls, "execute") and hasattr(fdef_cls, "finish"):
                self._fdef_cls = fdef_cls
                self._orig_fdef_execute = fdef_cls.execute
                self._orig_fdef_finish = fdef_cls.finish
                orig_exec = self._orig_fdef_execute
                orig_fin = self._orig_fdef_finish

                def _wrap_fdef_execute(fdef_self: Any, request: Any) -> Any:
                    scope = str(getattr(fdef_self, "scope", "function"))
                    is_shared = scope != "function"
                    argname = str(getattr(fdef_self, "argname", "fixture"))
                    prev_attr = rec_self._attr_to_node
                    prev_shared = rec_self._in_shared_fixture
                    prev_label = rec_self._active_shared_fixture_label
                    was_cached = is_shared and getattr(fdef_self, "cached_result", None) is not None
                    fdef_id = id(fdef_self)
                    fix_frame: _LruMissFrame | None = None
                    stack = _get_lru_stack()
                    swapped_cov = False
                    cov_ctrl: Any = None
                    saved_cov: tuple[Any, ...] | None = None
                    if is_shared:
                        rec_self._attr_to_node = False
                        rec_self._in_shared_fixture = True
                        rec_self._active_shared_fixture_label = f"{scope} {argname}"
                        if not was_cached and not _sink_is_isolated_fork(rec_self):
                            fix_fn = getattr(fdef_self, "func", None)
                            prev_hook = _in_hook()
                            _REPLAY_TLS.in_hook = True
                            try:
                                fix_code = getattr(fix_fn, "__code__", None)
                            finally:
                                _REPLAY_TLS.in_hook = prev_hook
                            fix_rel = (
                                _match_workspace_rel(fix_code.co_filename)
                                if fix_code is not None
                                else None
                            )
                            fix_qn = _norm_qualname(fix_code) if fix_code is not None else ""
                            fix_frame = _LruMissFrame(fix_rel or "", fix_qn if fix_rel else "")
                            stack.append(fix_frame)
                            swapped_cov, cov_ctrl, saved_cov = _wrap_cov_ctrl_swap(rec_self, fix_frame)
                    try:
                        res = orig_exec(fdef_self, request)
                    except BaseException:
                        if is_shared:
                            rec_self.hermetic = False
                            rec_self.file_poisoned = True
                            _append_reason(
                                rec_self.non_hermetic_reasons,
                                f"shared fixture exception ({scope} {argname})",
                            )
                        raise
                    finally:
                        if fix_frame is not None:
                            stack.pop()
                            _restore_cov_ctrl_swap(swapped_cov, cov_ctrl, saved_cov, fix_frame)
                            dep_slice = fix_frame.to_slice()
                            _SHARED_FIXTURE_DEPS[fdef_id] = dep_slice
                            if stack:
                                stack[-1].absorb_slice(dep_slice)
                            rec_self.absorb_lru_slice(dep_slice)
                        rec_self._attr_to_node = prev_attr
                        rec_self._in_shared_fixture = prev_shared
                        rec_self._active_shared_fixture_label = prev_label
                    if is_shared and was_cached:
                        dep = _SHARED_FIXTURE_DEPS.get(fdef_id)
                        if dep is not None:
                            if stack:
                                stack[-1].absorb_slice(dep)
                            rec_self.absorb_lru_slice(dep)
                    return res

                def _wrap_fdef_finish(fdef_self: Any, request: Any) -> Any:
                    scope = str(getattr(fdef_self, "scope", "function"))
                    is_shared = scope != "function"
                    argname = str(getattr(fdef_self, "argname", "fixture"))
                    prev_attr = rec_self._attr_to_node
                    prev_shared = rec_self._in_shared_fixture
                    prev_label = rec_self._active_shared_fixture_label
                    if is_shared:
                        rec_self._attr_to_node = False
                        rec_self._in_shared_fixture = True
                        rec_self._active_shared_fixture_label = f"{scope} {argname}"
                    try:
                        return orig_fin(fdef_self, request)
                    except BaseException:
                        if is_shared:
                            rec_self.hermetic = False
                            rec_self.file_poisoned = True
                            _append_reason(
                                rec_self.non_hermetic_reasons,
                                f"shared fixture exception ({scope} {argname})",
                            )
                        raise
                    finally:
                        if is_shared:
                            _SHARED_FIXTURE_DEPS.pop(id(fdef_self), None)
                        rec_self._attr_to_node = prev_attr
                        rec_self._in_shared_fixture = prev_shared
                        rec_self._active_shared_fixture_label = prev_label

                fdef_cls.execute = _wrap_fdef_execute
                fdef_cls.finish = _wrap_fdef_finish
        except Exception:
            self._fdef_cls = None
            self._orig_fdef_execute = None
            self._orig_fdef_finish = None

        if self.cov_ctrl is not None:
            self._saved_cov_hits = self.cov_ctrl.cov_hits
            self._saved_branch_arcs = self.cov_ctrl.branch_arcs
            self._saved_code_hits = self.cov_ctrl._code_hit_sets
            self._saved_code_arcs = self.cov_ctrl._code_arc_sets
            self._saved_bound_code_ids = self.cov_ctrl._bound_code_ids
            self._saved_legacy_first_dst = getattr(self.cov_ctrl, "_legacy_first_dst", None)
            self._saved_observer = getattr(self.cov_ctrl, "_replay_observer", None)
            if self.enable_cov:
                self.cov_ctrl.cov_hits = self.cap_cov
                self.cov_ctrl.branch_arcs = self.cap_branches
                self.cov_ctrl._code_hit_sets = {}
                self.cov_ctrl._code_arc_sets = {}
                self.cov_ctrl._bound_code_ids = set()
                if self._saved_legacy_first_dst is not None:
                    self.cov_ctrl._legacy_first_dst = {}
            self.cov_ctrl._replay_observer = self._on_code_start
            mon = getattr(self.cov_ctrl, "_mon", None)
            if mon is not None:
                try:
                    mon.restart_events()
                except Exception:
                    pass
        return self

    def __exit__(self, *_: Any) -> None:
        _restore_fs_hooks(self._saved_hooks)
        self._saved_hooks = None
        if self._orig_popen is not None:
            subprocess.Popen = self._orig_popen
            self._orig_popen = None
        if self._orig_os_system is not None:
            os.system = self._orig_os_system
            self._orig_os_system = None
        if self._fdef_cls is not None:
            if self._orig_fdef_execute is not None:
                self._fdef_cls.execute = self._orig_fdef_execute
                self._orig_fdef_execute = None
            if self._orig_fdef_finish is not None:
                self._fdef_cls.finish = self._orig_fdef_finish
                self._orig_fdef_finish = None
            self._fdef_cls = None
        self._current_nodeid = None
        self._attr_to_node = False
        self._paused = False
        self._paused_thread_id = None
        self._seen_codes.clear()
        self._seen_code_ids.clear()
        if self.cov_ctrl is not None:
            self.cov_ctrl._replay_observer = self._saved_observer
            if self.enable_cov and self._saved_cov_hits is not None:
                for rel, lines in self.cap_cov.items():
                    self._saved_cov_hits.setdefault(rel, set()).update(lines)
                for rel, arcs in self.cap_branches.items():
                    self._saved_branch_arcs.setdefault(rel, set()).update(arcs)
                self.cov_ctrl.cov_hits = self._saved_cov_hits
                self.cov_ctrl.branch_arcs = self._saved_branch_arcs
                self.cov_ctrl._code_hit_sets = self._saved_code_hits
                self.cov_ctrl._code_arc_sets = self._saved_code_arcs
                self.cov_ctrl._bound_code_ids = self._saved_bound_code_ids
                if self._saved_legacy_first_dst is not None:
                    self.cov_ctrl._legacy_first_dst = self._saved_legacy_first_dst

    def build_record(
        self,
        *,
        passed: int,
        failed: int,
        skipped: int,
        reruns: int,
        flaky: int,
        duration_ms: float,
        test_cases: list[dict[str, Any]],
        cleared_lastfailed: list[str],
        phase_durations: list[list[Any]],
    ) -> dict[str, Any]:
        cov_out: dict[str, set[int]] = {}
        br_out: dict[str, set[tuple[int, int]]] = {}
        if self.enable_cov:
            for k, v in self.cap_cov.items():
                cov_out.setdefault(k, set()).update(v)
            for mrel in self.touched_modules:
                if mrel in self.import_cov:
                    cov_out.setdefault(mrel, set()).update(self.import_cov[mrel])
            if self.cov_branch:
                for k, v in self.cap_branches.items():
                    br_out.setdefault(k, set()).update(v)
                for mrel in self.touched_modules:
                    if mrel in self.import_branches:
                        br_out.setdefault(mrel, set()).update(self.import_branches[mrel])
        return {
            "test_file": self.test_file,
            "passed": int(passed),
            "failed": int(failed),
            "skipped": int(skipped),
            "reruns": int(reruns),
            "flaky": int(flaky),
            "hermetic": bool(self.hermetic),
            "is_partial_slice": bool(self.is_partial_slice),
            "live_nodes": sorted(self.excluded_live_nodes | self.non_hermetic_nodes),
            "file_poisoned": bool(self.file_poisoned),
            "non_hermetic_reasons": list(self.non_hermetic_reasons),
            "touched_symbols": sorted([a, b] for (a, b) in self.touched_symbols),
            "code_inspected_symbols": sorted([a, b] for (a, b) in self.code_inspected_symbols),
            "touched_modules": sorted(self.touched_modules),
            "data_reads": [self.data_reads[k] for k in sorted(self.data_reads)],
            "dir_reads": [self.dir_reads[k] for k in sorted(self.dir_reads)],
            "used_binaries": [self.used_binaries[k] for k in sorted(self.used_binaries)],
            "runtime_env_keys": sorted(self.runtime_env_keys),
            "runtime_env_all": bool(self.runtime_env_all),
            "module_import_symbols": {
                m: sorted([a, b] for (a, b) in syms)
                for m, syms in sorted(self.module_import_symbols.items())
                if syms
            },
            "cov_lines": {k: sorted(v) for k, v in sorted(cov_out.items()) if v},
            "branch_arcs": {
                k: [[a, b] for (a, b) in sorted(v)] for k, v in sorted(br_out.items()) if v
            },
            "dyn_reach": {},
            "test_cases": list(test_cases),
            "cleared_lastfailed": list(cleared_lastfailed),
            "phase_durations": list(phase_durations),
            "duration_ms": round(float(duration_ms), 2),
            "collected_test_files": [self.test_file],
        }
