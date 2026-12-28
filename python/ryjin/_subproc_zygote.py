"""POSIX two-layer AF_UNIX + SCM_RIGHTS fork-server for Python child subprocesses.

`IsolatedForkServer` boots with `python -I` (stdlib only) to serve isolated `-I`
subprocesses without importing project or pytest modules. `ProjectForkServer`
pre-imports the target project's entry modules and warms safe helpers after
verifying single-threaded state and zero open inet sockets.
"""

from __future__ import annotations

import array
import atexit
import gc
import importlib
import importlib.util
import io
import json
import os
import random
import runpy
import select
import selectors
import shutil
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
import tomllib
import traceback
import types
import warnings
import zlib
from pathlib import Path
from typing import Any

_ORIG_POPEN = subprocess.Popen
_CURRENT_PY_REAL = os.path.realpath(sys.executable)
_CURRENT_PY_BIN_DIR = os.path.realpath(os.path.dirname(os.path.abspath(sys.executable)))
_IS_POSIX_SUPPORTED = (
    os.name == "posix"
    and hasattr(os, "fork")
    and hasattr(socket, "AF_UNIX")
    and hasattr(socket, "SCM_RIGHTS")
)

_FORBIDDEN_ISO_MODULES = (
    "asyncio",
    "pydantic",
    "msgspec",
    "anyio",
    "httpx",
    "httpx2",
    "cryptography",
    "pytest",
)
_EXCLUDED_MODULE_PREFIXES = (
    "pytest",
    "_pytest",
    "pluggy",
    "ryjin",
    "zygote_host",
)
_BYPASS_MODULE_NAMES = frozenset({"pytest", "pip", "ryjin"})
_ENV_INTERPRETER_SENSITIVE = (
    "PYTHONOPTIMIZE",
    "PYTHONUTF8",
    "PYTHONIOENCODING",
    "PYTHONNOUSERSITE",
    "PYTHONSAFEPATH",
    "PYTHONINSPECT",
    "PYTHONVERBOSE",
    "PYTHONCASEOK",
    "PYTHONLEGACYWINDOWSSTDIO",
    "PYTHONDEVMODE",
    "PYTHONWARNDEFAULTENCODING",
    "PYTHONINTMAXSTRDIGITS",
)
_LOCALE_ENV_KEYS = (
    "LC_ALL",
    "LC_CTYPE",
    "LANG",
    "PYTHONCOERCECLOCALE",
)
_SERVER_BOOT_STRIP_ENV = frozenset({
    "PYTHONPATH",
    "PYTHONWARNINGS",
    "PYTHONDONTWRITEBYTECODE",
    "PYTHONUNBUFFERED",
    "RYJIN_COV_BOOT_DIR",
})
_INTERNAL_ENV_KEYS = (
    "RYJIN_SUBPROC_ZYGOTE_ISO",
    "RYJIN_SUBPROC_ZYGOTE_PROJ",
)
_STARTUP_WARNING_FILTERS = list(warnings.filters)
_SELF_DIR_REAL = os.path.realpath(os.path.dirname(os.path.realpath(__file__)))
_BOOT_SITECUSTOMIZE_FILE = getattr(sys.modules.get("sitecustomize"), "__file__", None)
_BOOT_USERCUSTOMIZE_FILE = getattr(sys.modules.get("usercustomize"), "__file__", None)
_SAFE_INTERNAL_THREAD_NAMES = frozenset({"ryjin-sz-ctrl"})
_UMASK_LOCK = threading.Lock()
_LAST_KNOWN_UMASK: int | None = None
_DEFAULT_STDIN_ENC = getattr(sys.__stdin__, "encoding", None) or "utf-8"
_DEFAULT_STDIN_ERR = getattr(sys.__stdin__, "errors", None) or "surrogateescape"
_DEFAULT_STDOUT_ENC = getattr(sys.__stdout__, "encoding", None) or "utf-8"
_DEFAULT_STDOUT_ERR = getattr(sys.__stdout__, "errors", None) or "surrogateescape"
_DEFAULT_STDERR_ENC = getattr(sys.__stderr__, "encoding", None) or "utf-8"
_SERVER_INJECTED_SYS_PATH: set[str] = set()
_LAYER_MODS_CACHE: dict[str, frozenset[str]] = {}
_VALID_BASE_LAYERS = ("isolated", "project", "deps", "deps_hs0", "deps_e", "bare_e")


def _split_layer(layer: str) -> tuple[str, bool]:
    if layer.endswith("_b"):
        return (layer[:-2], True)
    return (layer, False)


def _process_threads_count() -> int:
    count = max(1, threading.active_count())
    try:
        with open("/proc/self/status", encoding="utf-8") as f:
            for line in f:
                if line.startswith("Threads:"):
                    count = max(count, int(line.split()[1]))
                    break
    except OSError:
        pass
    if sys.platform == "darwin":
        try:
            import ctypes

            lib = ctypes.CDLL("/usr/lib/libSystem.B.dylib")
            buf = ctypes.create_string_buffer(256)
            if lib.proc_pidinfo(os.getpid(), 4, 0, buf, 256) >= 88:
                (n_threads,) = struct.unpack_from("<I", buf.raw, 84)
                if n_threads > count:
                    count = int(n_threads)
        except Exception:
            pass
    return count


def _get_layer_loaded_mods(sock_path: str) -> frozenset[str]:
    cached = _LAYER_MODS_CACHE.get(sock_path)
    if cached is not None:
        return cached
    mods = set(getattr(sys, "stdlib_module_names", ())) | set(sys.builtin_module_names)
    mods_file = f"{sock_path}.mods"
    try:
        with open(mods_file, "r", encoding="utf-8") as f:
            data = json.load(f)
            if isinstance(data, list):
                mods.update(str(m) for m in data if isinstance(m, str) and m)
    except Exception:
        pass
    mods.discard("sitecustomize")
    mods.discard("usercustomize")
    mods.discard("__main__")
    frozen = frozenset(mods)
    _LAYER_MODS_CACHE[sock_path] = frozen
    return frozen


def _external_dirs_shadow_loaded(ext_dirs: list[str], loaded_mods: frozenset[str]) -> bool:
    for d in ext_dirs:
        if not os.path.isdir(d):
            continue
        try:
            entries = os.listdir(d)
        except OSError:
            continue
        for entry in entries:
            if (
                not entry
                or entry.startswith(".")
                or entry in ("__pycache__", "sitecustomize.py", "usercustomize.py", "__init__.py")
            ):
                continue
            if entry.endswith(".py"):
                stem = entry[:-3]
            elif ".cpython-" in entry or entry.endswith((".so", ".abi3.so", ".pyd")):
                stem = entry.split(".", 1)[0]
            elif os.path.isdir(os.path.join(d, entry)):
                stem = entry
            else:
                continue
            if stem in loaded_mods:
                return True
    return False


def _only_internal_threads() -> bool:
    cur = threading.current_thread()
    py_threads = threading.enumerate()
    for th in py_threads:
        if th is cur:
            continue
        if th.name not in _SAFE_INTERNAL_THREAD_NAMES:
            return False
    return _process_threads_count() <= len(py_threads)


def _read_current_umask() -> int | None:
    try:
        with open("/proc/self/status", encoding="utf-8") as f:
            for line in f:
                if line.startswith("Umask:"):
                    parts = line.split()
                    if len(parts) >= 2:
                        return int(parts[1], 8)
                    break
    except OSError:
        pass
    # Non-Linux POSIX lacks a read-only umask query; only probe when no user threads can race.
    if not _only_internal_threads():
        return None
    global _LAST_KNOWN_UMASK
    with _UMASK_LOCK:
        probe = 0o022 if _LAST_KNOWN_UMASK is None else _LAST_KNOWN_UMASK
        cur = os.umask(probe)
        if cur != probe:
            os.umask(cur)
        _LAST_KNOWN_UMASK = cur
        return cur


def _locale_env_compatible(eff_env: dict[str, str], sens: dict[str, Any]) -> bool:
    if all(eff_env.get(k) == sens.get(k) for k in _LOCALE_ENV_KEYS):
        return True
    if eff_env.get("PYTHONCOERCECLOCALE") == "0" or sens.get("PYTHONCOERCECLOCALE") == "0":
        return False
    if (
        sys.getfilesystemencoding().lower() in ("utf-8", "utf8")
        and _DEFAULT_STDOUT_ENC.lower() in ("utf-8", "utf8")
    ):
        eff_loc = (
            eff_env.get("LC_ALL")
            or eff_env.get("LC_CTYPE")
            or eff_env.get("LANG")
            or ""
        ).strip()
        return eff_loc == "" or eff_loc.lower().endswith((".utf-8", ".utf8"))
    return False


def _code_needs_direct_spawn(code_str: str, *, need_fresh_hash_seed: bool) -> bool:
    check_ppid = "getppid" in code_str
    check_hash = need_fresh_hash_seed and ("hash" in code_str)
    if not check_ppid and not check_hash:
        return False
    import ast as _ast

    try:
        tree = _ast.parse(code_str)
    except SyntaxError:
        return False
    for node in _ast.walk(tree):
        if check_ppid:
            if isinstance(node, _ast.Name) and node.id == "getppid":
                return True
            if isinstance(node, _ast.Attribute) and node.attr == "getppid":
                return True
            if isinstance(node, _ast.ImportFrom) and any(
                alias.name == "getppid" for alias in node.names
            ):
                return True
            if (
                isinstance(node, _ast.Call)
                and isinstance(node.func, _ast.Name)
                and node.func.id == "getattr"
                and len(node.args) >= 2
                and isinstance(node.args[1], _ast.Constant)
                and node.args[1].value == "getppid"
            ):
                return True
        if check_hash:
            if (
                isinstance(node, _ast.Name)
                and node.id == "hash"
                and isinstance(node.ctx, _ast.Load)
            ):
                return True
            if (
                isinstance(node, _ast.Attribute)
                and node.attr == "hash"
                and isinstance(node.value, _ast.Name)
                and node.value.id in ("builtins", "__builtins__")
            ):
                return True
            if isinstance(node, _ast.ImportFrom) and any(
                alias.name == "hash" for alias in node.names
            ):
                return True
            if (
                isinstance(node, _ast.Call)
                and isinstance(node.func, _ast.Name)
                and node.func.id == "getattr"
                and len(node.args) >= 2
                and isinstance(node.args[1], _ast.Constant)
                and node.args[1].value == "hash"
            ):
                return True
    return False


def _code_inspects_sys_modules(code_str: str) -> bool:
    if "modules" not in code_str:
        return False
    import ast as _ast

    try:
        tree = _ast.parse(code_str)
    except SyntaxError:
        return False
    sys_names = {"sys"}
    for node in _ast.walk(tree):
        if isinstance(node, _ast.Import):
            for alias in node.names:
                if alias.name == "sys" and alias.asname:
                    sys_names.add(alias.asname)
    for node in _ast.walk(tree):
        if isinstance(node, _ast.ImportFrom) and node.module == "sys":
            if any(alias.name == "modules" for alias in node.names):
                return True
        elif (
            isinstance(node, _ast.Attribute)
            and node.attr == "modules"
            and isinstance(node.value, _ast.Name)
            and node.value.id in sys_names
        ):
            return True
        elif (
            isinstance(node, _ast.Call)
            and isinstance(node.func, _ast.Name)
            and node.func.id in ("exec", "eval")
            and node.args
            and isinstance(node.args[0], _ast.Constant)
            and isinstance(node.args[0].value, str)
            and _code_inspects_sys_modules(node.args[0].value)
        ):
            return True
        elif (
            isinstance(node, _ast.Call)
            and isinstance(node.func, _ast.Name)
            and node.func.id == "getattr"
            and len(node.args) >= 2
            and isinstance(node.args[0], _ast.Name)
            and node.args[0].id in sys_names
            and isinstance(node.args[1], _ast.Constant)
            and node.args[1].value == "modules"
        ):
            return True
    return False


def _code_inspects_sys_flags(code_str: str) -> bool:
    if "flags" not in code_str:
        return False
    import ast as _ast

    try:
        tree = _ast.parse(code_str)
    except SyntaxError:
        return False
    sys_names = {"sys"}
    for node in _ast.walk(tree):
        if isinstance(node, _ast.Import):
            for alias in node.names:
                if alias.name == "sys" and alias.asname:
                    sys_names.add(alias.asname)
    for node in _ast.walk(tree):
        if isinstance(node, _ast.ImportFrom) and node.module == "sys":
            if any(alias.name == "flags" for alias in node.names):
                return True
        elif (
            isinstance(node, _ast.Attribute)
            and node.attr == "flags"
            and isinstance(node.value, _ast.Name)
            and node.value.id in sys_names
        ):
            return True
        elif (
            isinstance(node, _ast.Call)
            and isinstance(node.func, _ast.Name)
            and node.func.id in ("exec", "eval")
            and node.args
            and isinstance(node.args[0], _ast.Constant)
            and isinstance(node.args[0].value, str)
            and _code_inspects_sys_flags(node.args[0].value)
        ):
            return True
        elif (
            isinstance(node, _ast.Call)
            and isinstance(node.func, _ast.Name)
            and node.func.id == "getattr"
            and len(node.args) >= 2
            and isinstance(node.args[0], _ast.Name)
            and node.args[0].id in sys_names
            and isinstance(node.args[1], _ast.Constant)
            and node.args[1].value == "flags"
        ):
            return True
    return False


_FILE_FLAGS_CACHE: dict[tuple[str, int, int], bool] = {}


def _file_inspects_sys_flags(file_path: str) -> bool:
    try:
        st = os.stat(file_path)
    except OSError:
        return True
    if st.st_size > _MAX_HAZARD_SCAN_BYTES or not os.path.isfile(file_path):
        return True
    key = (file_path, st.st_mtime_ns, st.st_size)
    cached = _FILE_FLAGS_CACHE.get(key)
    if cached is not None:
        return cached
    try:
        with open(file_path, "r", encoding="utf-8", errors="ignore") as fh:
            src = fh.read()
    except OSError:
        return True
    res = _code_inspects_sys_flags(src)
    if len(_FILE_FLAGS_CACHE) >= 2048:
        _FILE_FLAGS_CACHE.clear()
    _FILE_FLAGS_CACHE[key] = res
    return res


def _entrypoint_inspects_sys_flags(
    mode: str,
    target: str,
    eff_cwd: str,
    eff_env: dict[str, str],
    root_dir: str,
    *,
    ignore_env: bool,
) -> bool:
    if mode == "c":
        return _code_inspects_sys_flags(target)
    if mode == "script":
        cand = target if os.path.isabs(target) else os.path.join(eff_cwd, target)
        if os.path.isdir(cand):
            cand = os.path.join(cand, "__main__.py")
        return _file_inspects_sys_flags(cand) if os.path.isfile(cand) else False
    if mode == "m":
        files = _resolve_module_entry_files(
            target, eff_cwd, eff_env, root_dir, ignore_env=ignore_env
        )
        return any(_file_inspects_sys_flags(fp) for fp in files)
    return True


_FILE_HAZARD_CACHE: dict[tuple[str, int, int], tuple[bool, bool, bool]] = {}
_MAX_HAZARD_SCAN_BYTES = 524_288


def _file_entrypoint_hazards(file_path: str) -> tuple[bool, bool, bool]:
    try:
        st = os.stat(file_path)
    except OSError:
        return (False, False, False)
    if st.st_size > _MAX_HAZARD_SCAN_BYTES or not os.path.isfile(file_path):
        return (False, False, False)
    key = (file_path, st.st_mtime_ns, st.st_size)
    cached = _FILE_HAZARD_CACHE.get(key)
    if cached is not None:
        return cached
    try:
        with open(file_path, "r", encoding="utf-8", errors="ignore") as fh:
            src = fh.read()
    except OSError:
        return (False, False, False)
    inspects_mod = _code_inspects_sys_modules(src)
    uses_ppid = _code_needs_direct_spawn(src, need_fresh_hash_seed=False)
    uses_hash = ("hash" in src) and (
        not uses_ppid and _code_needs_direct_spawn(src, need_fresh_hash_seed=True)
    )
    res = (inspects_mod, uses_ppid, uses_hash)
    if len(_FILE_HAZARD_CACHE) >= 2048:
        _FILE_HAZARD_CACHE.clear()
    _FILE_HAZARD_CACHE[key] = res
    return res


def _resolve_module_entry_files(
    target: str,
    eff_cwd: str,
    eff_env: dict[str, str],
    root_dir: str,
    *,
    ignore_env: bool,
) -> list[str]:
    if not target or not all(part.isidentifier() for part in target.split(".")):
        return []
    bases: list[str] = [eff_cwd]
    if not ignore_env:
        pp = eff_env.get("PYTHONPATH", "")
        if pp:
            for part in pp.split(os.pathsep):
                if part:
                    bases.append(part if os.path.isabs(part) else os.path.join(eff_cwd, part))
    if root_dir:
        bases.append(root_dir)
        bases.append(os.path.join(root_dir, "src"))
    rel_mod = target.replace(".", os.sep)
    seen: set[str] = set()
    for base in bases:
        if not base or base in seen:
            continue
        seen.add(base)
        py_file = os.path.join(base, f"{rel_mod}.py")
        if os.path.isfile(py_file):
            return [py_file]
        pkg_dir = os.path.join(base, rel_mod)
        pkg_main = os.path.join(pkg_dir, "__main__.py")
        if os.path.isfile(pkg_main):
            out = [pkg_main]
            pkg_init = os.path.join(pkg_dir, "__init__.py")
            if os.path.isfile(pkg_init):
                out.append(pkg_init)
            return out
    return []


def _entrypoint_hazards(
    mode: str,
    target: str,
    eff_cwd: str,
    eff_env: dict[str, str],
    root_dir: str,
    *,
    isolated: bool,
    ignore_env: bool,
    need_fresh_hash_seed: bool,
) -> tuple[bool, bool]:
    if mode == "c":
        is_mod = (not isolated) and _code_inspects_sys_modules(target)
        need_sp = _code_needs_direct_spawn(target, need_fresh_hash_seed=need_fresh_hash_seed)
        return (is_mod, need_sp)
    if isolated:
        return (False, False)
    if mode == "script":
        cand = target if os.path.isabs(target) else os.path.join(eff_cwd, target)
        if os.path.isdir(cand):
            cand = os.path.join(cand, "__main__.py")
        files = [cand] if os.path.isfile(cand) else []
    elif mode == "m":
        files = _resolve_module_entry_files(
            target, eff_cwd, eff_env, root_dir, ignore_env=ignore_env
        )
    else:
        return (False, False)
    inspects_mod = False
    need_sp = False
    for fp in files:
        im, up, uh = _file_entrypoint_hazards(fp)
        if im:
            inspects_mod = True
        if up or (need_fresh_hash_seed and uh):
            need_sp = True
        if inspects_mod and need_sp:
            break
    return (inspects_mod, need_sp)


_ACTIVE_CONFIG: dict[str, Any] | None = None
_INSTALLED = False


def is_supported() -> bool:
    return _IS_POSIX_SUPPORTED


def _send_frame_fds(sock: socket.socket, payload: dict[str, Any], fds: list[int] | None = None) -> None:
    body = json.dumps(payload, ensure_ascii=False).encode("utf-8")
    data = struct.pack("!I", len(body)) + body
    if fds:
        anc = [(socket.SOL_SOCKET, socket.SCM_RIGHTS, array.array("i", fds))]
        sent = sock.sendmsg([data], anc)
        if sent < len(data):
            sock.sendall(data[sent:])
    else:
        sock.sendall(data)


def _recv_exact(sock: socket.socket, n: int) -> bytes:
    buf = bytearray()
    while len(buf) < n:
        chunk = sock.recv(n - len(buf))
        if not chunk:
            raise EOFError("socket closed")
        buf.extend(chunk)
    return bytes(buf)


def _recv_frame_fds(sock: socket.socket, expect_fds: int = 0) -> tuple[dict[str, Any], list[int]]:
    if expect_fds <= 0:
        hdr = _recv_exact(sock, 4)
        (length,) = struct.unpack("!I", hdr)
        body = _recv_exact(sock, length)
        return json.loads(body.decode("utf-8")), []

    anc_size = socket.CMSG_SPACE(expect_fds * array.array("i").itemsize)
    fds: list[int] = []
    buf = bytearray()
    try:
        msg, ancdata, _flags, _addr = sock.recvmsg(65536, anc_size)
        if not msg:
            raise EOFError("socket closed")
        buf.extend(msg)
        for cmsg_level, cmsg_type, cmsg_data in ancdata:
            if cmsg_level == socket.SOL_SOCKET and cmsg_type == socket.SCM_RIGHTS:
                arr = array.array("i")
                arr.frombytes(cmsg_data[: len(cmsg_data) - (len(cmsg_data) % arr.itemsize)])
                fds.extend(arr)
        while len(buf) < 4:
            chunk = sock.recv(4 - len(buf))
            if not chunk:
                raise EOFError("socket closed")
            buf.extend(chunk)
        (length,) = struct.unpack("!I", bytes(buf[:4]))
        while len(buf) < 4 + length:
            chunk = sock.recv(min(65536, 4 + length - len(buf)))
            if not chunk:
                raise EOFError("socket closed")
            buf.extend(chunk)
        payload = json.loads(bytes(buf[4 : 4 + length]).decode("utf-8"))
        return payload, fds
    except BaseException:
        for fd in fds:
            try:
                os.close(fd)
            except OSError:
                pass
        raise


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


_UNSAFE_PREWARM_REQUIRES = frozenset({"typeguard", "beartype", "pytest", "coverage"})


def _dist_requires_unsafe_instrumentation(dist_name: str) -> bool:
    """Skip speculative pre-imports of packages depending on runtime instrumentation libraries."""
    try:
        import importlib.metadata as _ilm

        reqs = _ilm.requires(dist_name) or ()
    except Exception:
        return False
    for req in reqs:
        head, _, marker = req.partition(";")
        if marker and "extra" in marker:
            continue
        dep = head.strip()
        for sep in ("[", "<", ">", "=", "!", "~", " "):
            dep = dep.split(sep, 1)[0].strip()
        if dep.lower().replace("-", "_") in _UNSAFE_PREWARM_REQUIRES:
            return True
    return False


def _parse_pkg_list_env(raw: str) -> list[str]:
    text = raw.strip()
    if not text:
        return []
    if text.startswith("["):
        try:
            parsed = json.loads(text)
            if isinstance(parsed, list):
                return [str(x).strip() for x in parsed if isinstance(x, str) and x.strip()]
        except Exception:
            pass
    parts: list[str] = []
    for chunk in text.replace(os.pathsep, ",").split(","):
        item = chunk.strip()
        if item:
            parts.append(item)
    return parts


def _extract_pkg_names_from_source(raw: str, root_real: str) -> set[str]:
    out: set[str] = set()
    s = raw.strip().replace("\\", "/")
    if not s or s in (".", "./"):
        return out
    root_posix = root_real.replace("\\", "/").rstrip("/")
    if root_posix and s.startswith(root_posix + "/"):
        s = s[len(root_posix) + 1 :]
    elif root_posix and s == root_posix:
        return out
    while s.startswith("./"):
        s = s[2:]
    if s.startswith("src/"):
        s = s[4:]
    s = s.rstrip("/")
    if s.endswith(".py"):
        s = s[:-3]
    if not s or s == ".":
        return out
    candidates = [
        s.split("/", 1)[0].split(".", 1)[0],
        s.rsplit("/", 1)[-1].split(".", 1)[0],
    ]
    for cand in candidates:
        c = cand.strip()
        if c and c != ".":
            norm = c.replace("-", "_")
            out.add(c)
            out.add(norm)
            out.add(norm.lower())
    return out


def _collect_excluded_preimport_names(
    root: Path,
    cov_sources: list[str] | None = None,
) -> set[str]:
    root_real = os.path.realpath(str(root))
    excluded: set[str] = set()
    skip_dirs = {
        ".venv",
        "venv",
        "env",
        "__pycache__",
        "build",
        "dist",
        "node_modules",
        "target",
    }
    for is_src, base in ((False, root), (True, root / "src")):
        if not base.is_dir():
            continue
        try:
            entries = list(base.iterdir())
        except OSError:
            continue
        for entry in entries:
            name = entry.name
            if (
                not name
                or name.startswith(".")
                or name in skip_dirs
                or name.endswith((".egg-info", ".dist-info"))
            ):
                continue
            if entry.is_file() and name.endswith(".py"):
                stem = entry.stem
                if stem:
                    excluded.add(stem)
                    excluded.add(stem.lower())
            elif entry.is_dir() and (is_src or (entry / "__init__.py").is_file()):
                excluded.add(name)
                excluded.add(name.lower())

    pp = root / "pyproject.toml"
    if pp.is_file():
        try:
            data = tomllib.loads(pp.read_text(encoding="utf-8"))
            proj_name = (data.get("project") or {}).get("name")
            if isinstance(proj_name, str) and proj_name.strip():
                excluded.update(_extract_pkg_names_from_source(proj_name, root_real))
            cov_cfg = ((data.get("tool") or {}).get("coverage") or {}).get("run") or {}
            cov_src_cfg = cov_cfg.get("source")
            if isinstance(cov_src_cfg, list):
                for item in cov_src_cfg:
                    if isinstance(item, str):
                        excluded.update(_extract_pkg_names_from_source(item, root_real))
            elif isinstance(cov_src_cfg, str):
                excluded.update(_extract_pkg_names_from_source(cov_src_cfg, root_real))
        except Exception:
            pass

    for env_key in ("RYJIN_SUBPROC_FIRST_PARTY", "RYJIN_COV_SOURCES"):
        raw_env = os.environ.get(env_key, "")
        for item in _parse_pkg_list_env(raw_env):
            excluded.update(_extract_pkg_names_from_source(item, root_real))

    for item in cov_sources or ():
        if isinstance(item, str):
            excluded.update(_extract_pkg_names_from_source(item, root_real))

    return excluded


def _discover_third_party_deps(
    root: Path,
    cov_sources: list[str] | None = None,
) -> list[str]:
    pp = root / "pyproject.toml"
    if not pp.is_file():
        return []
    try:
        data = tomllib.loads(pp.read_text(encoding="utf-8"))
        deps = (data.get("project") or {}).get("dependencies") or []
    except Exception:
        return []
    root_real = os.path.realpath(str(root))
    excluded = _collect_excluded_preimport_names(root, cov_sources=cov_sources)
    mods: list[str] = []
    for raw in deps:
        if not isinstance(raw, str):
            continue
        head = raw.split(";", 1)[0].strip()
        for sep in ("[", "<", ">", "=", "!", "~", " "):
            head = head.split(sep, 1)[0].strip()
        norm = head.replace("-", "_")
        if (
            norm
            and norm.isidentifier()
            and norm not in excluded
            and norm.lower() not in excluded
            and norm not in _EXCLUDED_MODULE_PREFIXES
            and norm.lower() not in _UNSAFE_PREWARM_REQUIRES
            and not _dist_requires_unsafe_instrumentation(head)
            and not _spec_resolves_inside_root(norm, root_real)
        ):
            mods.append(norm)
    seen: set[str] = set()
    out: list[str] = []
    for m in mods:
        if m not in seen:
            seen.add(m)
            out.append(m)
    return out[:16]


def _spec_resolves_inside_root(mod_name: str, root_real: str) -> bool:
    if not mod_name:
        return True
    try:
        spec = importlib.util.find_spec(mod_name)
    except Exception:
        return True
    if spec is None:
        return True
    root_norm = os.path.normcase(root_real)
    root_pre = root_norm if root_norm.endswith(os.sep) else root_norm + os.sep
    venv_parts = {".venv", "venv", "site-packages", "dist-packages", "_pytest", "pluggy"}

    def _is_first_party_path(p_val: Any) -> bool:
        if not isinstance(p_val, (str, os.PathLike)):
            return False
        try:
            raw_p = os.fspath(p_val)
        except TypeError:
            return False
        if not isinstance(raw_p, str) or not raw_p or raw_p in ("built-in", "frozen"):
            return False
        real_p = os.path.normcase(os.path.realpath(raw_p))
        if not (real_p == root_norm or real_p.startswith(root_pre)):
            return False
        rel_p = real_p[len(root_pre) :].replace("\\", "/") if real_p.startswith(root_pre) else ""
        if rel_p:
            parts = rel_p.split("/")
            if any(pt in venv_parts or pt.startswith(".venv") for pt in parts):
                return False
        return True

    if _is_first_party_path(spec.origin):
        return True
    if spec.submodule_search_locations:
        for loc in spec.submodule_search_locations:
            if _is_first_party_path(loc):
                return True
    return False


def _discover_project_preimports(
    root: Path,
    prewarm_cexts: list[str] | None = None,
    allow_project_scripts: bool = True,
    cov_sources: list[str] | None = None,
) -> list[str]:
    root_real = os.path.realpath(str(root))
    excluded = _collect_excluded_preimport_names(root, cov_sources=cov_sources)
    blocked_threaded: set[str] = set()
    try:
        cache_path = root / ".ryjin_cache" / "threaded_cexts_v1.json"
        if cache_path.is_file():
            raw = json.loads(cache_path.read_text(encoding="utf-8"))
            if isinstance(raw, list):
                blocked_threaded = {str(x) for x in raw if isinstance(x, str) and x}
    except Exception:
        blocked_threaded = set()
    mods: list[str] = []
    for raw_m in prewarm_cexts or ():
        if not isinstance(raw_m, str):
            continue
        m = raw_m.strip()
        top = m.split(".", 1)[0]
        if (
            m
            and m not in blocked_threaded
            and top not in excluded
            and top.lower() not in excluded
            and top not in _EXCLUDED_MODULE_PREFIXES
            and not _spec_resolves_inside_root(m, root_real)
        ):
            mods.append(m)
    for dep_m in _discover_third_party_deps(root, cov_sources=cov_sources):
        top = dep_m.split(".", 1)[0]
        if (
            dep_m not in blocked_threaded
            and top not in excluded
            and top.lower() not in excluded
            and not _spec_resolves_inside_root(dep_m, root_real)
        ):
            mods.append(dep_m)
    if allow_project_scripts:
        pp = root / "pyproject.toml"
        if pp.is_file():
            try:
                data = tomllib.loads(pp.read_text(encoding="utf-8"))
                scripts = (data.get("project") or {}).get("scripts") or {}
                if isinstance(scripts, dict):
                    for target in scripts.values():
                        if isinstance(target, str):
                            mod = target.split(":", 1)[0].strip()
                            top = mod.split(".", 1)[0]
                            if (
                                mod
                                and top not in _EXCLUDED_MODULE_PREFIXES
                                and top not in excluded
                                and top.lower() not in excluded
                            ):
                                mods.append(mod)
            except Exception:
                pass
    seen: set[str] = set()
    out: list[str] = []
    for m in mods:
        if m not in seen:
            seen.add(m)
            out.append(m)
    return out[:24]


_COV_OPCODE_TABLES: tuple[
    frozenset[int], frozenset[int], frozenset[int], frozenset[int], tuple[int, ...]
] | None = None


def _get_cov_opcode_tables() -> tuple[
    frozenset[int], frozenset[int], frozenset[int], frozenset[int], tuple[int, ...]
]:
    global _COV_OPCODE_TABLES
    if _COV_OPCODE_TABLES is not None:
        return _COV_OPCODE_TABLES
    import dis as _dis
    import opcode as _opcode
    from collections.abc import Mapping as _Mapping

    jmp_ops = frozenset(
        _dis.opmap[n]
        for n in ("JUMP_FORWARD", "JUMP_BACKWARD", "JUMP_BACKWARD_NO_INTERRUPT")
        if n in _dis.opmap
    )
    ret_ops = frozenset(
        _dis.opmap[n]
        for n in ("RETURN_VALUE", "RETURN_CONST", "RETURN_GENERATOR")
        if n in _dis.opmap
    )
    raise_ops = frozenset(
        _dis.opmap[n]
        for n in ("RAISE_VARARGS", "RERAISE")
        if n in _dis.opmap
    )
    j_ops = frozenset(_dis.hasjrel) | frozenset(_dis.hasjabs)
    ext_arg_op = _dis.opmap.get("EXTENDED_ARG", -1)
    cache_op = _dis.opmap.get("CACHE", -1)
    inline_caches = getattr(_opcode, "_inline_cache_entries", None)
    opname = _dis.opname
    step_list = [0] * 256
    for op in range(256):
        if op in ret_ops:
            step_list[op] = -1
        elif (
            op in jmp_ops
            or op in j_ops
            or op in raise_ops
            or op == ext_arg_op
            or op == cache_op
            or op >= len(opname)
            or opname[op].startswith("<")
        ):
            step_list[op] = 0
        else:
            if isinstance(inline_caches, _Mapping):
                ce = int(inline_caches.get(opname[op], inline_caches.get(op, 0)))
            elif inline_caches is not None and op < len(inline_caches):
                ce = int(inline_caches[op])
            else:
                ce = 0
            step_list[op] = 2 + 2 * ce
    _COV_OPCODE_TABLES = (jmp_ops, ret_ops, raise_ops, j_ops, tuple(step_list))
    return _COV_OPCODE_TABLES


def _install_grandchild_coverage(req: dict[str, Any]) -> Any:
    spool_dir = str(req.get("cov_spool_dir") or "")
    src_root = str(req.get("cov_src_root") or "")
    subproc_cov = bool(req.get("subproc_cov", False))
    subproc_branch = bool(req.get("subproc_branch", False))
    cov_paths_raw = str(req.get("cov_paths_json") or "")
    ml_cache_dir = str(req.get("cov_ml_cache_dir") or "")
    cov_rel_prefixes_raw = str(req.get("cov_rel_prefixes_json") or "")
    cov_explicit_raw = str(req.get("cov_explicit_targets_json") or "")
    force_settrace = bool(req.get("force_settrace", False))
    active_test = str(req.get("active_test_file") or "")
    if not spool_dir or not src_root:
        return lambda exiting=False: None
    if getattr(sys, "_ryjin_subproc_cov_pid", None) == os.getpid():
        return lambda exiting=False: None
    sys._ryjin_subproc_cov_pid = os.getpid()

    import marshal
    import re as _re

    root_real = os.path.realpath(src_root)
    root_posix = root_real.replace("\\", "/").rstrip("/")
    prefix = root_real if root_real.endswith(os.sep) else root_real + os.sep
    excl_parts = {".venv", "venv", "site-packages", "dist-packages", "_pytest", "pluggy"}
    explicit_targets: list[tuple[str, str, bool]] = []
    if cov_explicit_raw:
        try:
            parsed_exp = json.loads(cov_explicit_raw)
            if isinstance(parsed_exp, list):
                for item in parsed_exp:
                    if isinstance(item, list) and len(item) >= 3:
                        canon_p = os.path.realpath(str(item[0])).rstrip(os.sep)
                        rel_key = str(item[1]).replace("\\", "/").rstrip("/")
                        if canon_p and rel_key:
                            explicit_targets.append((canon_p, rel_key, bool(item[2])))
        except Exception:
            explicit_targets = []
    cov_rel_prefixes: tuple[str, ...] = ()
    if cov_rel_prefixes_raw:
        try:
            parsed_prefixes = json.loads(cov_rel_prefixes_raw)
            if isinstance(parsed_prefixes, list):
                cov_rel_prefixes = tuple(
                    str(p).replace("\\", "/").rstrip("/")
                    for p in parsed_prefixes
                    if isinstance(p, str) and p.replace("\\", "/").rstrip("/")
                )
        except Exception:
            cov_rel_prefixes = ()
    cov_path_rules: list[tuple[str, list[Any]]] = []
    raw_cov_paths: list[Any] = []
    if cov_paths_raw:
        try:
            parsed_cov_paths = json.loads(cov_paths_raw)
            if isinstance(parsed_cov_paths, list):
                raw_cov_paths = parsed_cov_paths
            for grp in raw_cov_paths:
                if not isinstance(grp, list) or len(grp) < 2:
                    continue
                cr = str(grp[0]).strip().replace("\\", "/").rstrip("/")
                while cr.startswith("./"):
                    cr = cr[2:]
                if os.path.isabs(cr):
                    creal = os.path.realpath(cr).replace("\\", "/").rstrip("/")
                    if creal == root_posix:
                        crel = ""
                    elif creal.startswith(root_posix + "/"):
                        crel = creal[len(root_posix) + 1 :]
                    else:
                        continue
                else:
                    crel = "" if cr in ("", ".") else cr
                pats = []
                for ra in grp[1:]:
                    al = str(ra).strip().replace("\\", "/").rstrip("/")
                    while al.startswith("./"):
                        al = al[2:]
                    if not al:
                        continue
                    body = "".join(".*" if c == "*" else ("." if c == "?" else _re.escape(c)) for c in al)
                    pre = "^" if (al.startswith("/") or al.startswith("*")) else "(?:^|/)"
                    try:
                        pats.append(_re.compile(f"{pre}{body}(?:/(?P<suffix>.+)|$)"))
                    except _re.error:
                        pass
                if pats:
                    cov_path_rules.append((crel, pats))
        except Exception:
            cov_path_rules = []

    fast_reject_prefixes: tuple[str, ...] = ()
    if not cov_path_rules and not explicit_targets:
        rej: list[str] = []
        for p_raw in (sys.base_prefix, sys.exec_prefix):
            if not p_raw:
                continue
            pr = os.path.realpath(p_raw)
            pr_sep = pr if pr.endswith(os.sep) else pr + os.sep
            if not root_real.startswith(pr_sep) and root_real != pr:
                rej.append(pr_sep)
                if p_raw != pr:
                    raw_sep = p_raw if p_raw.endswith(os.sep) else p_raw + os.sep
                    rej.append(raw_sep)
        for vname in (".venv", "venv"):
            rej.append(os.path.join(root_real, vname) + os.sep)
        fast_reject_prefixes = tuple(dict.fromkeys(rej))

    lines: dict[str, set[int]] = {}
    branches: dict[str, set[tuple[int, int]]] = {}
    reached: set[str] = set()
    rel_cache: dict[str, str] = {}
    off_cache: dict[int, dict[int, int]] = {}
    code_bytes_cache: dict[int, bytes] = {}
    trail_cache: dict[int, dict[int, tuple[int, int | None, int | None]]] = {}
    ml_cache: dict[str, dict[int, int]] = {}
    bound_ids: set[int] = set()
    code_rel: dict[int, str] = {}
    code_refs: list[Any] = []
    self_file = os.path.realpath(__file__)
    use_ml_disk = bool(ml_cache_dir and os.path.isdir(ml_cache_dir))

    import dis as _dis

    _jmp_ops, _ret_ops, _raise_ops, _j_ops, _step_size = _get_cov_opcode_tables()

    def _inst_map(co: Any) -> dict[int, tuple[int, int | None, int | None]]:
        cid = id(co)
        im = trail_cache.get(cid)
        if im is not None:
            return im
        raw_insts = list(_dis.get_instructions(co))
        im = {}
        for idx_i, inst in enumerate(raw_insts):
            nxt = raw_insts[idx_i + 1].offset if idx_i + 1 < len(raw_insts) else None
            jt_raw = getattr(inst, "jump_target", None)
            if isinstance(jt_raw, int):
                jt: int | None = jt_raw
            elif inst.opcode in _j_ops and isinstance(inst.argval, int):
                jt = inst.argval
            else:
                jt = None
            im[inst.offset] = (inst.opcode, jt, nxt)
        trail_cache[cid] = im
        if cid not in bound_ids:
            code_refs.append(co)
        return im

    def _get_ml(fn: str) -> dict[int, int]:
        ml = ml_cache.get(fn)
        if ml is not None:
            return ml
        ml = {}
        cache_fp = ""
        if fn and not fn.startswith("<"):
            if use_ml_disk:
                try:
                    st = os.stat(fn)
                    h = zlib.crc32(os.fsencode(fn)) & 0xFFFFFFFF
                    cache_fp = os.path.join(
                        ml_cache_dir, f"ml_{h:08x}_{st.st_mtime_ns}_{st.st_size}.marshal"
                    )
                    if os.path.isfile(cache_fp):
                        with open(cache_fp, "rb") as cfh:
                            loaded = marshal.loads(cfh.read())
                        if isinstance(loaded, dict):
                            ml_cache[fn] = loaded
                            return loaded
                except Exception:
                    cache_fp = ""
            try:
                import ast as _ast

                with open(fn, "rb") as _fh:
                    raw = _fh.read()
                tree = _ast.parse(raw, filename=fn)
                lraw = raw.splitlines()
                nl = len(lraw)

                def _mr(s: int, e: int) -> None:
                    if e > s:
                        for ln in range(s, e + 1):
                            ml[ln] = s

                def _fsl(st: Any) -> int:
                    ds = getattr(st, "decorator_list", None)
                    return min(st.lineno, ds[0].lineno) if ds else st.lineno

                def _he(s: int, ee: int, body: list[Any], lim: int | None = None) -> int:
                    lm = (_fsl(body[0]) - 1) if body else (lim if lim is not None else ee)
                    h = ee
                    for ln in range(ee + 1, min(lm, nl) + 1):
                        t = lraw[ln - 1].strip()
                        if t and not t.startswith(b"#"):
                            h = ln
                    return max(s, h)

                def _fkb(lno: int, kw: bytes, mlno: int) -> int:
                    ln = lno
                    while ln > mlno:
                        t = lraw[ln - 1].lstrip()
                        if t.startswith(kw) and (len(t) == len(kw) or t[len(kw) : len(kw) + 1] in (b" ", b"\t", b"(", b":")):
                            return ln
                        ln -= 1
                    return lno

                def _vis(stmts: list[Any]) -> None:
                    for st in stmts:
                        s = getattr(st, "lineno", None)
                        e = getattr(st, "end_lineno", None)
                        if s is None or e is None:
                            continue
                        if isinstance(st, _ast.If):
                            _mr(s, _he(s, st.test.end_lineno or s, st.body))
                            _vis(st.body)
                            _vis(st.orelse)
                        elif isinstance(st, (_ast.For, _ast.AsyncFor)):
                            _mr(s, _he(s, max(st.target.end_lineno or s, st.iter.end_lineno or s), st.body))
                            _vis(st.body)
                            _vis(st.orelse)
                        elif isinstance(st, _ast.While):
                            _mr(s, _he(s, st.test.end_lineno or s, st.body))
                            _vis(st.body)
                            _vis(st.orelse)
                        elif isinstance(st, (_ast.With, _ast.AsyncWith)):
                            le = s
                            for it in st.items:
                                le = max(
                                    le,
                                    it.context_expr.end_lineno or s,
                                    (it.optional_vars.end_lineno or s) if it.optional_vars else s,
                                )
                            _mr(s, _he(s, le, st.body))
                            _vis(st.body)
                        elif isinstance(st, _ast.Match):
                            se = st.subject.end_lineno or s
                            fc = (_fkb(st.cases[0].pattern.lineno, b"case", se) - 1) if st.cases else se
                            _mr(s, _he(s, se, [], fc))
                            pe = se
                            for cs in st.cases:
                                cl = _fkb(cs.pattern.lineno, b"case", pe)
                                ce = max(cs.pattern.end_lineno or cl, (cs.guard.end_lineno or cl) if cs.guard else cl)
                                _mr(cl, _he(cl, ce, cs.body))
                                _vis(cs.body)
                                if cs.body:
                                    pe = cs.body[-1].end_lineno or ce
                        elif isinstance(st, (_ast.Try, _ast.TryStar)):
                            _vis(st.body)
                            for h in st.handlers:
                                _mr(h.lineno, _he(h.lineno, (h.type.end_lineno or h.lineno) if h.type else h.lineno, h.body))
                                _vis(h.body)
                            _vis(st.orelse)
                            _vis(st.finalbody)
                        elif isinstance(st, (_ast.FunctionDef, _ast.AsyncFunctionDef, _ast.ClassDef)):
                            for dc in st.decorator_list:
                                _mr(dc.lineno, dc.end_lineno or dc.lineno)
                            if st.body:
                                _mr(s, _he(s, s, st.body))
                            _vis(st.body)
                        else:
                            _mr(s, e)

                _vis(tree.body)
                if cache_fp:
                    tmp_fp = f"{cache_fp}.{os.getpid()}.tmp"
                    try:
                        with open(tmp_fp, "wb") as cfh:
                            cfh.write(marshal.dumps(ml))
                        os.replace(tmp_fp, cache_fp)
                    except Exception:
                        try:
                            os.unlink(tmp_fp)
                        except OSError:
                            pass
            except Exception:
                ml = {}
        ml_cache[fn] = ml
        return ml

    def _resolve_arc(co: Any, src_off: int, dst_off: int) -> tuple[int, int] | None:
        cid = id(co)
        omap = off_cache.get(cid)
        if omap is None:
            omap = _o2l(co)
        raw_fl = _lookup_line(omap, src_off)
        if raw_fl is None:
            return None
        fn = co.co_filename
        ml = ml_cache.get(fn)
        if ml is None:
            ml = _get_ml(fn)
        fl = ml.get(raw_fl, raw_fl) if ml else raw_fl
        raw_tl = _lookup_line(omap, dst_off)
        tl = (ml.get(raw_tl, raw_tl) if ml else raw_tl) if raw_tl is not None else None
        if tl is not None and tl != fl:
            return (fl, tl)
        code_bytes = code_bytes_cache.get(cid)
        if code_bytes is None:
            code_bytes = co.co_code
            code_bytes_cache[cid] = code_bytes
        n_bytes = len(code_bytes)
        cur_off = dst_off
        tl = None
        need_inst_map = False
        while 0 <= cur_off < n_bytes:
            raw_l2 = _lookup_line(omap, cur_off)
            if raw_l2 is not None:
                l2 = ml.get(raw_l2, raw_l2) if ml else raw_l2
                if l2 != fl:
                    tl = l2
                    break
            step = _step_size[code_bytes[cur_off]]
            if step > 0:
                cur_off += step
                continue
            if step == -1:
                tl = -(co.co_firstlineno or 1)
                break
            need_inst_map = True
            break
        if need_inst_map:
            im = _inst_map(co)
            if cur_off not in im:
                return None
            cur: int | None = cur_off
            seen: set[int] = set()
            while cur is not None and cur not in seen:
                seen.add(cur)
                info = im.get(cur)
                if info is None:
                    break
                raw_l2 = _lookup_line(omap, cur)
                if raw_l2 is not None:
                    l2 = ml.get(raw_l2, raw_l2) if ml else raw_l2
                    if l2 != fl:
                        tl = l2
                        break
                op, jt, nxt = info
                if op in _jmp_ops and jt is not None:
                    cur = jt
                    continue
                if op in _ret_ops:
                    tl = -(co.co_firstlineno or 1)
                    break
                if op in _raise_ops or jt is not None:
                    break
                cur = nxt
        if tl is None or tl == fl:
            return None
        return (fl, tl)

    def _remap(real: str) -> str:
        if not cov_path_rules:
            return ""
        np = real.replace("\\", "/")
        for crel, pats in cov_path_rules:
            for pat in pats:
                m = pat.search(np)
                if not m:
                    continue
                suf = (m.group("suffix") or "").lstrip("/")
                cand = f"{crel}/{suf}" if (crel and suf) else (crel or suf)
                cand = cand.strip("/")
                if not cand or any(seg in excl_parts for seg in cand.split("/")):
                    continue
                if os.path.isfile(os.path.join(root_real, *cand.split("/"))):
                    return cand
        return ""

    def _match_explicit(real: str) -> str | None:
        if not explicit_targets:
            return None
        for canon_p, rel_key, is_test_target in explicit_targets:
            if real == canon_p:
                return rel_key
            c_pre = canon_p if canon_p.endswith(os.sep) else canon_p + os.sep
            if real.startswith(c_pre):
                sub = real[len(c_pre) :].replace("\\", "/")
                if not is_test_target:
                    sp = sub.split("/")
                    sf = sp[-1]
                    if (
                        sf == "conftest.py"
                        or (sf.startswith("test_") and sf.endswith(".py"))
                        or sf.endswith("_test.py")
                        or any(seg in ("tests", "testing") for seg in sp[:-1])
                    ):
                        return ""
                return f"{rel_key}/{sub}"
        return None

    def _to_rel(fn: str) -> str:
        cached = rel_cache.get(fn)
        if cached is not None:
            return cached
        if not fn or fn.startswith("<"):
            rel_cache[fn] = ""
            return ""
        if fast_reject_prefixes and fn.startswith(fast_reject_prefixes):
            rel_cache[fn] = ""
            return ""
        real = os.path.realpath(fn)
        if real == self_file:
            rel_cache[fn] = ""
            return ""
        exp_hit = _match_explicit(real)
        if exp_hit is not None:
            rel_cache[fn] = exp_hit
            return exp_hit
        if real.startswith(prefix):
            rel = real[len(prefix) :].replace("\\", "/")
            parts = rel.split("/")
            if parts[-1] == "zygote_host.py" or any(p in excl_parts for p in parts):
                rel = _remap(real)
        else:
            rel = _remap(real)
        rel_cache[fn] = rel
        return rel

    from bisect import bisect_right as _bisect_right

    def _lookup_line(tbl: tuple[tuple[int, ...], tuple[int, ...], tuple[int, ...]], off: int) -> int | None:
        starts, ends, lns = tbl
        idx = _bisect_right(starts, off) - 1
        if idx >= 0 and off < ends[idx]:
            return lns[idx]
        return None

    def _o2l(co: Any) -> Any:
        cid = id(co)
        tbl = off_cache.get(cid)
        if tbl is not None:
            return tbl
        starts: list[int] = []
        ends: list[int] = []
        lns: list[int] = []
        for s, e, ln in co.co_lines():
            if ln is not None:
                starts.append(s)
                ends.append(e)
                lns.append(ln)
        tbl = (tuple(starts), tuple(ends), tuple(lns))
        off_cache[cid] = tbl
        if cid not in bound_ids:
            code_refs.append(co)
        return tbl

    mon = None if force_settrace else getattr(sys, "monitoring", None)
    tool_id = getattr(mon, "COVERAGE_ID", 1) if mon is not None else 1
    mon_ok = False
    used_settrace = False
    cov_obj: Any = None
    if mon is not None:
        try:
            disable = mon.DISABLE
            mon.restart_events()
            mon.use_tool_id(tool_id, "ryjin_subproc_cov")
            if subproc_cov:
                local_mask = mon.events.LINE
                has_split = False
                if subproc_branch:
                    has_split = (
                        os.environ.get("RYJIN_FORCE_LEGACY_BRANCH") != "1"
                        and hasattr(mon.events, "BRANCH_LEFT")
                        and hasattr(mon.events, "BRANCH_RIGHT")
                    )
                    local_mask |= mon.events.PY_RETURN
                    if has_split:
                        local_mask |= mon.events.BRANCH_LEFT | mon.events.BRANCH_RIGHT
                    elif hasattr(mon.events, "BRANCH"):
                        local_mask |= mon.events.BRANCH

                def _on_start_cov(code: Any, _off: int) -> Any:
                    if code.co_name == "__annotate__":
                        return disable
                    rel = _to_rel(code.co_filename)
                    if not rel:
                        return disable
                    reached.add(rel)
                    if cov_rel_prefixes and not any(
                        rel == p or rel.startswith(p + "/") for p in cov_rel_prefixes
                    ):
                        return disable
                    cid = id(code)
                    if cid not in bound_ids:
                        bound_ids.add(cid)
                        code_rel[cid] = rel
                        code_refs.append(code)
                        try:
                            mon.set_local_events(tool_id, code, local_mask)
                        except Exception:
                            pass
                    return disable

                def _on_line(code: Any, lineno: int) -> Any:
                    rel = code_rel.get(id(code))
                    if rel is not None:
                        s = lines.get(rel)
                        if s is None:
                            s = set()
                            lines[rel] = s
                        s.add(lineno)
                    return disable

                mon.register_callback(tool_id, mon.events.PY_START, _on_start_cov)
                mon.register_callback(tool_id, mon.events.LINE, _on_line)
                if subproc_branch:
                    first_br: dict[tuple[int, int], int] = {}

                    def _on_ret(code: Any, off: int, _retval: Any) -> Any:
                        cid = id(code)
                        rel = code_rel.get(cid)
                        if rel is None:
                            return disable
                        om = off_cache.get(cid)
                        if om is not None:
                            fl = _lookup_line(om, off)
                        else:
                            fl = None
                            for s, e, ln in code.co_lines():
                                if s <= off < e:
                                    fl = ln
                                    break
                        if fl is not None:
                            bs = branches.get(rel)
                            if bs is None:
                                bs = set()
                                branches[rel] = bs
                            bs.add((fl, -(code.co_firstlineno or 1)))
                        return disable

                    def _on_br(code: Any, src_off: int, dst_off: int) -> Any:
                        cid = id(code)
                        rel = code_rel.get(cid)
                        if rel is None:
                            return disable
                        if not has_split:
                            key = (cid, src_off)
                            first = first_br.get(key)
                            if first == dst_off:
                                return None
                        arc = _resolve_arc(code, src_off, dst_off)
                        if arc is not None:
                            bs = branches.get(rel)
                            if bs is None:
                                bs = set()
                                branches[rel] = bs
                            bs.add(arc)
                        if has_split:
                            return disable
                        if first is None:
                            first_br[key] = dst_off
                            return None
                        return disable

                    mon.register_callback(tool_id, mon.events.PY_RETURN, _on_ret)
                    if has_split:
                        mon.register_callback(tool_id, mon.events.BRANCH_LEFT, _on_br)
                        mon.register_callback(tool_id, mon.events.BRANCH_RIGHT, _on_br)
                    elif hasattr(mon.events, "BRANCH"):
                        mon.register_callback(tool_id, mon.events.BRANCH, _on_br)
                mon.set_events(tool_id, mon.events.PY_START)
            else:
                def _on_start(code: Any, _off: int) -> Any:
                    rel = _to_rel(code.co_filename)
                    if rel:
                        reached.add(rel)
                    return disable

                mon.register_callback(tool_id, mon.events.PY_START, _on_start)
                mon.set_events(tool_id, mon.events.PY_START)
            mon_ok = True
        except Exception:
            mon_ok = False
    if not mon_ok and subproc_cov and not force_settrace:
        try:
            import coverage as _cov_mod

            cov_kwargs: dict[str, Any] = {
                "data_file": None,
                "branch": subproc_branch,
                "config_file": False,
                "auto_data": False,
            }
            alias_dirs: list[str] = []
            has_unanchored_alias = False
            if raw_cov_paths:
                import glob as _glob

                sp_entries: list[tuple[str, str, str]] = []
                for sp in sys.path:
                    if not sp or not os.path.isdir(sp):
                        continue
                    sp_norm = sp.replace("\\", "/").rstrip("/")
                    sp_real = os.path.realpath(sp).replace("\\", "/").rstrip("/")
                    if os.path.basename(sp_real) in ("site-packages", "dist-packages"):
                        sp_entries.append((sp, sp_norm, sp_real))
                sp_flags = _re.IGNORECASE if os.name == "nt" else 0
                sp_excl = {"__pycache__", "tests", "test", "docs", "scripts", "node_modules"}
                for grp in raw_cov_paths:
                    if not isinstance(grp, list) or len(grp) < 2:
                        continue
                    cr = str(grp[0]).strip().replace("\\", "/").rstrip("/")
                    while cr.startswith("./"):
                        cr = cr[2:]
                    if os.path.isabs(cr):
                        canon_dir = os.path.normpath(cr)
                    elif cr in ("", "."):
                        canon_dir = root_real
                    else:
                        canon_dir = os.path.normpath(os.path.join(root_real, *cr.split("/")))
                    canon_pkgs: list[str] | None = None
                    for ra in grp[1:]:
                        al = str(ra).strip().replace("\\", "/").rstrip("/")
                        while al.startswith("./"):
                            al = al[2:]
                        if not al:
                            continue
                        if al[0] in ("*", "?", "["):
                            has_unanchored_alias = True
                            continue
                        if (
                            al in ("site-packages", "dist-packages")
                            or al.endswith("/site-packages")
                            or al.endswith("/dist-packages")
                        ):
                            body = "".join(".*" if c == "*" else ("." if c == "?" else _re.escape(c)) for c in al)
                            pre = "^" if al.startswith("/") else "(?:^|/)"
                            try:
                                sp_pat = _re.compile(f"{pre}{body}$", sp_flags)
                            except _re.error:
                                continue
                            matched_sps: list[str] = []
                            for sp_raw, sp_norm, sp_real in sp_entries:
                                if (sp_pat.search(sp_norm) or sp_pat.search(sp_real)) and sp_raw not in matched_sps:
                                    matched_sps.append(sp_raw)
                            if not matched_sps or not os.path.isdir(canon_dir):
                                continue
                            if canon_pkgs is None:
                                canon_pkgs = []
                                try:
                                    for ent in os.listdir(canon_dir):
                                        if ent.startswith(".") or ent in sp_excl:
                                            continue
                                        if os.path.isdir(os.path.join(canon_dir, ent)) and ent not in canon_pkgs:
                                            canon_pkgs.append(ent)
                                except OSError:
                                    pass
                            for sp_raw in matched_sps:
                                for ent in canon_pkgs:
                                    cand_sp = os.path.join(sp_raw, ent)
                                    if os.path.isdir(cand_sp) and cand_sp not in alias_dirs:
                                        alias_dirs.append(cand_sp)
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
            alias_needs_sp = any(
                seg in ("site-packages", "dist-packages")
                for d in alias_dirs
                for seg in d.replace("\\", "/").split("/")
            )
            if explicit_targets or alias_needs_sp:
                c_sources: list[str] = []
                for cp, _, _ in explicit_targets:
                    d_src = os.path.dirname(cp) if os.path.isfile(cp) else cp
                    if d_src and d_src not in c_sources:
                        c_sources.append(d_src)
                for ad in alias_dirs:
                    if ad not in c_sources:
                        c_sources.append(ad)
                if cov_rel_prefixes:
                    for pref in cov_rel_prefixes:
                        p_abs = os.path.normpath(os.path.join(root_real, *pref.split("/")))
                        if os.path.isdir(p_abs):
                            if p_abs not in c_sources:
                                c_sources.append(p_abs)
                        elif os.path.isfile(p_abs):
                            p_dir = os.path.dirname(p_abs)
                            if p_dir and p_dir not in c_sources:
                                c_sources.append(p_dir)
                elif root_real not in c_sources:
                    c_sources.append(root_real)
                needs_sp = any(
                    seg in ("site-packages", "dist-packages")
                    for d in c_sources
                    for seg in d.replace("\\", "/").split("/")
                )
                if c_sources and not (has_unanchored_alias and not needs_sp):
                    cov_kwargs["source"] = c_sources
            with warnings.catch_warnings():
                warnings.simplefilter("ignore")
                cov_obj = _cov_mod.Coverage(**cov_kwargs)
                cov_obj.start()
        except Exception:
            cov_obj = None
    if not mon_ok and cov_obj is None:
        def _st_trace(frame: Any, event: str, _arg: Any) -> Any:
            if event != "call" or frame.f_code.co_name == "__annotate__":
                return None
            rel = _to_rel(frame.f_code.co_filename)
            if not rel:
                return None
            reached.add(rel)
            if not subproc_cov:
                return None
            ls = lines.setdefault(rel, set())
            if subproc_branch:
                bs = branches.setdefault(rel, set())
                prev_ln = [None]

                def _loc(fr: Any, ev: str, _a: Any) -> Any:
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

            def _loc_l(fr: Any, ev: str, _a: Any) -> Any:
                if ev == "line":
                    ls.add(fr.f_lineno)
                return _loc_l

            return _loc_l

        sys.settrace(_st_trace)
        used_settrace = True

    flushed_pid = [0]

    def _collect_cov_obj() -> None:
        if cov_obj is None:
            return
        try:
            with warnings.catch_warnings():
                warnings.simplefilter("ignore")
                cov_obj.stop()
                collector = getattr(cov_obj, "_collector", None)
                if (
                    collector is not None
                    and hasattr(collector, "flush_data")
                    and hasattr(cov_obj, "_data")
                ):
                    cov_obj._init()
                    cov_obj._init_data(suffix=None)
                    cov_obj._post_init()
                    collector.flush_data()
                    data = cov_obj._data
                    if data is None:
                        data = cov_obj.get_data()
                else:
                    data = cov_obj.get_data()
            for mf in data.measured_files():
                rel = _to_rel(mf)
                if not rel:
                    continue
                if cov_rel_prefixes and not any(
                    rel == p or rel.startswith(p + "/") for p in cov_rel_prefixes
                ):
                    continue
                if subproc_branch:
                    raw_arcs = data.arcs(mf) or ()
                    if raw_arcs:
                        reached.add(rel)
                        ls = lines.setdefault(rel, set())
                        bs = branches.setdefault(rel, set())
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
                        reached.add(rel)
                        lines.setdefault(rel, set()).update(int(x) for x in raw_lns if x > 0)
        except Exception:
            pass

    def _flush(exiting: bool = False) -> None:
        cur_pid = os.getpid()
        if flushed_pid[0] == cur_pid:
            return
        _sig_blocked = False
        _has_mask = hasattr(signal, "pthread_sigmask")
        if _has_mask:
            try:
                signal.pthread_sigmask(signal.SIG_BLOCK, {signal.SIGTERM})
                _sig_blocked = True
            except Exception:
                pass
        try:
            if flushed_pid[0] == cur_pid:
                return
            flushed_pid[0] = cur_pid
            if used_settrace:
                sys.settrace(None)
            _collect_cov_obj()
            if lines or reached or branches:
                try:
                    payload = marshal.dumps({
                        "test_file": active_test,
                        "lines": {k: tuple(sorted(v)) for k, v in lines.items()},
                        "branches": {k: tuple(sorted(v)) for k, v in branches.items()},
                        "reached": tuple(sorted(reached)),
                    })
                    base = os.path.join(spool_dir, f"spool_{cur_pid}_{time.time_ns()}.marshal")
                    tmp = base + ".tmp"
                    with open(tmp, "wb") as f:
                        f.write(payload)
                    os.replace(tmp, base)
                except Exception:
                    pass
            if mon_ok and mon is not None:
                if not exiting:
                    for co in code_refs:
                        try:
                            mon.set_local_events(tool_id, co, 0)
                        except Exception:
                            pass
                try:
                    mon.set_events(tool_id, 0)
                    mon.free_tool_id(tool_id)
                except Exception:
                    pass
        finally:
            if _sig_blocked:
                try:
                    signal.pthread_sigmask(signal.SIG_UNBLOCK, {signal.SIGTERM})
                except Exception:
                    pass

    def _after_fork_child() -> None:
        lines.clear()
        branches.clear()
        reached.clear()
        flushed_pid[0] = 0
        sys._ryjin_subproc_cov_pid = os.getpid()
        if cov_obj is not None:
            try:
                cov_obj.erase()
                cov_obj.start()
            except Exception:
                pass

    if hasattr(os, "register_at_fork"):
        try:
            os.register_at_fork(after_in_child=_after_fork_child)
        except Exception:
            pass

    _orig_exit = os._exit
    if not getattr(_orig_exit, "_ryjin_cov_wrapped", False):
        def _wrapped_os_exit(code: int) -> Any:
            try:
                _flush(True)
            except Exception:
                pass
            _orig_exit(code)

        _wrapped_os_exit._ryjin_cov_wrapped = True  # type: ignore[attr-defined]
        os._exit = _wrapped_os_exit

    try:
        if signal.getsignal(signal.SIGTERM) in (signal.SIG_DFL, None):
            def _on_sigterm(_signum: int, _frame: Any) -> None:
                try:
                    _flush()
                except Exception:
                    pass
                try:
                    signal.signal(signal.SIGTERM, signal.SIG_DFL)
                    os.kill(os.getpid(), signal.SIGTERM)
                except OSError:
                    os._exit(143)

            signal.signal(signal.SIGTERM, _on_sigterm)
    except Exception:
        pass

    return _flush


def _run_grandchild(req: dict[str, Any], fds: list[int], close_extra: list[int], isolated: bool) -> None:
    exit_code = 0
    unhandled_sigint = False
    flush_cov: Any = lambda exiting=False: None
    try:
        in_fd, out_fd, err_fd = fds[0], fds[1], fds[2]
        os.dup2(in_fd, 0)
        os.dup2(out_fd, 1)
        os.dup2(err_fd, 2)
        for fd in (*fds, *close_extra):
            if fd > 2:
                try:
                    os.close(fd)
                except OSError:
                    pass
        try:
            os.closerange(3, 4096)
        except OSError:
            pass

        try:
            signal.signal(signal.SIGPIPE, signal.SIG_IGN)
        except (OSError, ValueError):
            pass
        try:
            signal.signal(signal.SIGINT, signal.default_int_handler)
        except (OSError, ValueError):
            pass
        for sig in (signal.SIGTERM, signal.SIGHUP, signal.SIGQUIT):
            try:
                signal.signal(sig, signal.SIG_DFL)
            except (OSError, ValueError):
                pass
        try:
            signal.set_wakeup_fd(-1)
        except (OSError, ValueError):
            pass

        random.seed()

        env = req.get("env")
        if isinstance(env, dict):
            os.environ.clear()
            for k, v in env.items():
                if k not in _INTERNAL_ENV_KEYS:
                    os.environ[str(k)] = str(v)
        cwd = req.get("cwd")
        if cwd:
            os.chdir(str(cwd))
        _mp_proc = sys.modules.get("multiprocessing.process")
        if _mp_proc is not None and hasattr(_mp_proc, "ORIGINAL_DIR"):
            _mp_proc.ORIGINAL_DIR = os.path.abspath(os.getcwd())
        umask_val = req.get("umask")
        if isinstance(umask_val, int) and umask_val >= 0:
            os.umask(umask_val)
        rlim = req.get("rlimit_nofile")
        if isinstance(rlim, (list, tuple)) and len(rlim) == 2:
            try:
                import resource as _resource

                _resource.setrlimit(_resource.RLIMIT_NOFILE, (int(rlim[0]), int(rlim[1])))
            except Exception:
                pass

        ignore_env = bool(req.get("ignore_env", False)) or isolated
        no_user_site = bool(req.get("no_user_site", False)) or isolated
        safe_path = bool(req.get("safe_path", False)) or isolated
        if ignore_env:
            sys.dont_write_bytecode = bool(req.get("dont_write_bytecode", False))
        else:
            sys.dont_write_bytecode = bool(
                req.get("dont_write_bytecode", False) or os.environ.get("PYTHONDONTWRITEBYTECODE")
            )

        clean_sys_path: list[str] = []
        drop_paths = {_SELF_DIR_REAL, *_SERVER_INJECTED_SYS_PATH}
        for entry in sys.path:
            if not entry:
                continue
            try:
                if os.path.realpath(entry) in drop_paths:
                    continue
            except OSError:
                pass
            clean_sys_path.append(entry)
        sys.path[:] = clean_sys_path

        if not isolated and not ignore_env:
            pp = os.environ.get("PYTHONPATH", "")
            boot_dir = os.environ.get("RYJIN_COV_BOOT_DIR", "")
            boot_real = os.path.realpath(boot_dir) if boot_dir else ""
            if pp:
                for entry in reversed(pp.split(os.pathsep)):
                    if not entry:
                        continue
                    abs_e = os.path.abspath(entry)
                    if boot_real and os.path.realpath(abs_e) == boot_real:
                        continue
                    if abs_e not in sys.path:
                        sys.path.insert(0, abs_e)

        warnings.filters[:] = list(_STARTUP_WARNING_FILTERS)
        warnings._filters_mutated()
        wopts: list[str] = []
        if not ignore_env:
            pw_env = os.environ.get("PYTHONWARNINGS", "")
            if pw_env:
                wopts.extend(p for p in pw_env.split(",") if p)
        for wopt in req.get("warnopts") or ():
            ws = str(wopt)
            if ws:
                wopts.append(ws)
        sys.warnoptions[:] = wopts
        if wopts:
            warnings._processoptions(wopts)

        # Rebind stdio to fresh wrappers preserving interpreter defaults unless PYTHONIOENCODING overrides.
        unbuf = bool(
            req.get("unbuffered", False)
            or ((not isolated and not ignore_env) and bool(os.environ.get("PYTHONUNBUFFERED", "")))
        )
        io_enc_raw = "" if ignore_env else os.environ.get("PYTHONIOENCODING", "")
        if ":" in io_enc_raw:
            io_enc, io_err = io_enc_raw.split(":", 1)
        else:
            io_enc, io_err = io_enc_raw, ""
        if io_enc_raw:
            in_enc = io_enc or _DEFAULT_STDIN_ENC
            out_enc = io_enc or _DEFAULT_STDOUT_ENC
            err_enc = io_enc or _DEFAULT_STDERR_ENC
            in_err = io_err or ("strict" if io_enc else _DEFAULT_STDIN_ERR)
            out_err = io_err or ("strict" if io_enc else _DEFAULT_STDOUT_ERR)
            err_err = io_err or "backslashreplace"
        else:
            in_enc, in_err = _DEFAULT_STDIN_ENC, _DEFAULT_STDIN_ERR
            out_enc, out_err = _DEFAULT_STDOUT_ENC, _DEFAULT_STDOUT_ERR
            err_enc, err_err = _DEFAULT_STDERR_ENC, "backslashreplace"
        sys.stdin = open(0, "r", closefd=False, encoding=in_enc, errors=in_err)
        if unbuf:
            sys.stdout = io.TextIOWrapper(
                io.FileIO(1, "w", closefd=False),
                encoding=out_enc,
                errors=out_err,
                line_buffering=False,
                write_through=True,
            )
            sys.stderr = io.TextIOWrapper(
                io.FileIO(2, "w", closefd=False),
                encoding=err_enc,
                errors=err_err,
                line_buffering=False,
                write_through=True,
            )
        else:
            sys.stdout = open(
                1,
                "w",
                buffering=(1 if os.isatty(1) else -1),
                closefd=False,
                encoding=out_enc,
                errors=out_err,
            )
            sys.stderr = open(
                2,
                "w",
                buffering=1,
                closefd=False,
                encoding=err_enc,
                errors=err_err,
            )
        sys.__stdin__ = sys.stdin
        sys.__stdout__ = sys.stdout
        sys.__stderr__ = sys.stderr

        flush_cov = _install_grandchild_coverage(req)

        mode = str(req["mode"])
        target = str(req["target"])
        extra_args = [str(a) for a in (req.get("args") or ())]
        if mode == "c":
            sys.argv = ["-c", *extra_args]
        else:
            sys.argv = [target, *extra_args]
        orig_argv = req.get("orig_argv")
        if isinstance(orig_argv, list) and hasattr(sys, "orig_argv"):
            sys.orig_argv[:] = [str(a) for a in orig_argv]

        if not isolated and not ignore_env:
            import importlib.machinery as _machinery
            import site as _site

            sc_spec = _machinery.PathFinder.find_spec("sitecustomize", sys.path)
            sc_origin = getattr(sc_spec, "origin", None)
            if sc_spec is not None and sc_origin and sc_origin != _BOOT_SITECUSTOMIZE_FILE:
                sys.modules.pop("sitecustomize", None)
                try:
                    importlib.import_module("sitecustomize")
                except ImportError as sc_imp_err:
                    if sc_imp_err.name != "sitecustomize":
                        sys.stderr.write(
                            "Error in sitecustomize; set PYTHONVERBOSE for traceback:\n"
                            f"{sc_imp_err.__class__.__name__}: {sc_imp_err}\n"
                        )
                except Exception as sc_err:
                    sys.stderr.write(
                        "Error in sitecustomize; set PYTHONVERBOSE for traceback:\n"
                        f"{sc_err.__class__.__name__}: {sc_err}\n"
                    )
            if not no_user_site and getattr(_site, "ENABLE_USER_SITE", False):
                uc_spec = _machinery.PathFinder.find_spec("usercustomize", sys.path)
                uc_origin = getattr(uc_spec, "origin", None)
                if uc_spec is not None and uc_origin and uc_origin != _BOOT_USERCUSTOMIZE_FILE:
                    sys.modules.pop("usercustomize", None)
                    try:
                        importlib.import_module("usercustomize")
                    except ImportError as uc_imp_err:
                        if uc_imp_err.name != "usercustomize":
                            sys.stderr.write(
                                "Error in usercustomize; set PYTHONVERBOSE for traceback:\n"
                                f"{uc_imp_err.__class__.__name__}: {uc_imp_err}\n"
                            )
                    except Exception as uc_err:
                        sys.stderr.write(
                            "Error in usercustomize; set PYTHONVERBOSE for traceback:\n"
                            f"{uc_err.__class__.__name__}: {uc_err}\n"
                        )

        _orig_main = sys.modules.get("__main__")
        fresh_main = types.ModuleType("__main__")
        fresh_main.__builtins__ = __builtins__
        sys.modules["__main__"] = fresh_main
        # Keep __mp_main__ aligned with __main__ when multiprocessing was pre-imported before fork.
        if "__mp_main__" in sys.modules or "multiprocessing" in sys.modules:
            sys.modules["__mp_main__"] = fresh_main
        if mode == "c":
            if not isolated and not safe_path:
                sys.path.insert(0, "")
            fresh_main.__doc__ = None
            fresh_main.__package__ = None
            fresh_main.__loader__ = getattr(_orig_main, "__loader__", None)
            fresh_main.__spec__ = None
            exec(compile(target, "<string>", "exec"), fresh_main.__dict__)
        elif mode == "m":
            if not isolated and not safe_path:
                sys.path.insert(0, os.getcwd())
            runpy._run_module_as_main(target, alter_argv=True)
        else:
            script_abs = os.path.abspath(target)
            from pkgutil import get_importer as _get_importer

            if _get_importer(script_abs) is not None:
                sys.path.insert(0, script_abs)
                runpy._run_module_as_main("__main__", alter_argv=False)
            else:
                if not isolated and not safe_path:
                    sys.path.insert(0, os.path.dirname(os.path.realpath(script_abs)))
                # Read via public stdlib APIs so rewritten scripts execute fresh bytecode across Python 3.11-3.15+.
                import pkgutil as _pkgutil

                with io.open_code(script_abs) as _sf:
                    code = _pkgutil.read_code(_sf)
                    if code is None:
                        _sf.seek(0)
                        code = compile(_sf.read(), script_abs, "exec", dont_inherit=True)
                fresh_main.__dict__.update(
                    __name__="__main__",
                    __file__=script_abs,
                    __cached__=None,
                    __doc__=None,
                    __loader__=None,
                    __package__=None,
                    __spec__=None,
                )
                exec(code, fresh_main.__dict__)
    except SystemExit as se:
        if se.code is None:
            exit_code = 0
        elif isinstance(se.code, int):
            exit_code = se.code
        else:
            try:
                sys.stderr.write(f"{se.code}\n")
                sys.stderr.flush()
            except Exception:
                pass
            exit_code = 1
    except KeyboardInterrupt as exc:
        try:
            tb = exc.__traceback__.tb_next if exc.__traceback__ is not None else None
            traceback.print_exception(type(exc), exc, tb, file=sys.stderr)
            sys.stderr.flush()
        except Exception:
            pass
        unhandled_sigint = True
        exit_code = 130
    except BaseException as exc:
        try:
            tb = exc.__traceback__.tb_next if exc.__traceback__ is not None else None
            traceback.print_exception(type(exc), exc, tb, file=sys.stderr)
            sys.stderr.flush()
        except Exception:
            pass
        exit_code = 1
    finally:
        try:
            threading._shutdown()
        except Exception:
            pass
        try:
            atexit._run_exitfuncs()
        except Exception:
            pass
        try:
            flush_cov(True)
        except Exception:
            pass
        try:
            sys.stdout.flush()
        except Exception:
            pass
        try:
            sys.stderr.flush()
        except Exception:
            pass
        if unhandled_sigint:
            try:
                signal.signal(signal.SIGINT, signal.SIG_DFL)
                os.kill(os.getpid(), signal.SIGINT)
            except OSError:
                pass
        os._exit(exit_code & 0xFF)


def _server_main(
    layer: str,
    sock_path: str,
    lifeline_fd: int,
    root_dir: str,
    prewarm_cexts: list[str] | None = None,
    allow_project_scripts: bool = True,
    cov_sources: list[str] | None = None,
) -> int:
    global _BOOT_SITECUSTOMIZE_FILE, _BOOT_USERCUSTOMIZE_FILE
    _BOOT_SITECUSTOMIZE_FILE = getattr(sys.modules.get("sitecustomize"), "__file__", None)
    _BOOT_USERCUSTOMIZE_FILE = getattr(sys.modules.get("usercustomize"), "__file__", None)
    _SERVER_INJECTED_SYS_PATH.clear()
    sys.path[:] = [e for e in sys.path if not e or os.path.realpath(e) != _SELF_DIR_REAL]
    base_layer, _no_bc = _split_layer(layer)
    isolated = base_layer == "isolated"
    bare_e = base_layer == "bare_e"
    deps_only = base_layer in ("deps", "deps_hs0", "deps_e")
    if isolated:
        if _process_threads_count() != 1:
            return 2
        if any(m in sys.modules for m in _FORBIDDEN_ISO_MODULES):
            return 3
    elif bare_e:
        if _process_threads_count() != 1 or _has_open_inet_sockets():
            return 4
    elif deps_only:
        root_path = Path(root_dir)
        root_real = os.path.realpath(root_dir)
        root_pre = root_real if root_real.endswith(os.sep) else root_real + os.sep
        excluded_tops = _collect_excluded_preimport_names(root_path, cov_sources=cov_sources)
        for mod_name in _discover_project_preimports(
            root_path,
            prewarm_cexts=prewarm_cexts,
            allow_project_scripts=False,
            cov_sources=cov_sources,
        ):
            try:
                before = set(sys.modules.keys())
                importlib.import_module(mod_name)
                for added in list(set(sys.modules.keys()) - before):
                    added_top = added.split(".", 1)[0]
                    if added_top in excluded_tops or added_top.lower() in excluded_tops:
                        sys.modules.pop(added, None)
                        continue
                    mobj = sys.modules.get(added)
                    mfile = getattr(mobj, "__file__", None)
                    if isinstance(mfile, str) and mfile:
                        mreal = os.path.realpath(mfile)
                        if mreal == root_real or mreal.startswith(root_pre):
                            rel_p = mreal[len(root_pre) :].replace("\\", "/") if mreal.startswith(root_pre) else ""
                            parts = rel_p.split("/") if rel_p else []
                            if not any(pt in (".venv", "venv", "site-packages", "dist-packages") or pt.startswith(".venv") for pt in parts):
                                sys.modules.pop(added, None)
            except Exception:
                pass
        if _process_threads_count() != 1 or _has_open_inet_sockets():
            return 4
    else:
        root = Path(root_dir)
        if allow_project_scripts:
            existing_real = {os.path.realpath(x) for x in sys.path if x}
            for p_cand in (root / "src", root):
                if p_cand.is_dir():
                    ps = str(p_cand)
                    ps_real = os.path.realpath(ps)
                    if ps_real not in existing_real:
                        sys.path.insert(0, ps)
                        existing_real.add(ps_real)
                        _SERVER_INJECTED_SYS_PATH.add(ps_real)
        for mod_name in _discover_project_preimports(
            root,
            prewarm_cexts=prewarm_cexts,
            allow_project_scripts=allow_project_scripts,
            cov_sources=cov_sources,
        ):
            try:
                mod = importlib.import_module(mod_name)
                if hasattr(mod, "__all__"):
                    _ = list(getattr(mod, "__all__", ()))
            except Exception:
                pass
        black_mod = sys.modules.get("black")
        if black_mod is not None and hasattr(black_mod, "format_str"):
            try:
                black_mod.format_str("x=1\n", mode=black_mod.Mode())
            except Exception:
                pass
        if _process_threads_count() != 1 or _has_open_inet_sockets():
            return 4

    wake_r, wake_w = os.pipe()
    os.set_blocking(wake_r, False)
    os.set_blocking(wake_w, False)
    signal.signal(signal.SIGCHLD, lambda *_: None)
    signal.set_wakeup_fd(wake_w)

    mods_path = f"{sock_path}.mods"
    try:
        loaded_tops = sorted({
            m.split(".", 1)[0]
            for m in sys.modules
            if m and m not in ("sitecustomize", "usercustomize", "__main__")
        })
        mods_tmp = f"{mods_path}.tmp"
        with open(mods_tmp, "w", encoding="utf-8") as mf:
            json.dump(loaded_tops, mf)
        os.chmod(mods_tmp, 0o600)
        os.replace(mods_tmp, mods_path)
    except OSError:
        pass

    try:
        os.unlink(sock_path)
    except OSError:
        pass
    srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    srv.bind(sock_path)
    os.chmod(sock_path, 0o600)
    srv.listen(32)
    srv.setblocking(False)

    os.set_blocking(lifeline_fd, False)
    sel = selectors.DefaultSelector()
    sel.register(srv, selectors.EVENT_READ, ("accept", None))
    sel.register(lifeline_fd, selectors.EVENT_READ, ("lifeline", None))
    sel.register(wake_r, selectors.EVENT_READ, ("sigchld", None))

    pending_children: dict[int, socket.socket] = {}
    running = True

    def _on_term_signal(_signum: int, _frame: Any) -> None:
        nonlocal running
        running = False

    for _sig_name in ("SIGTERM", "SIGHUP"):
        _sig = getattr(signal, _sig_name, None)
        if _sig is not None:
            try:
                signal.signal(_sig, _on_term_signal)
            except (OSError, ValueError):
                pass

    def _reap_all() -> None:
        while True:
            try:
                pid, status = os.waitpid(-1, os.WNOHANG)
            except ChildProcessError:
                break
            except OSError:
                break
            if pid == 0:
                break
            cli = pending_children.pop(pid, None)
            if cli is not None:
                code = os.waitstatus_to_exitcode(status)
                try:
                    _send_frame_fds(cli, {"exit_code": code})
                except OSError:
                    pass
                try:
                    cli.close()
                except OSError:
                    pass

    try:
        while running:
            for key, _mask in sel.select(timeout=1.0):
                kind = key.data[0]
                if kind == "lifeline":
                    data = os.read(lifeline_fd, 64)
                    if not data:
                        running = False
                        break
                elif kind == "sigchld":
                    try:
                        os.read(wake_r, 4096)
                    except OSError:
                        pass
                    if not running:
                        break
                    _reap_all()
                elif kind == "accept":
                    try:
                        conn, _ = srv.accept()
                    except OSError:
                        continue
                    conn.settimeout(5.0)
                    fds: list[int] = []
                    try:
                        req, fds = _recv_frame_fds(conn, expect_fds=3)
                        if len(fds) != 3:
                            for fd in fds:
                                try:
                                    os.close(fd)
                                except OSError:
                                    pass
                            fds = []
                            _send_frame_fds(conn, {"error": "expected 3 stdio fds"})
                            conn.close()
                            continue
                        sys.stdout.flush()
                        sys.stderr.flush()
                        pid = os.fork()
                        if pid == 0:
                            _run_grandchild(
                                req,
                                fds,
                                [srv.fileno(), conn.fileno(), lifeline_fd, wake_r, wake_w],
                                isolated=isolated,
                            )
                        for fd in fds:
                            try:
                                os.close(fd)
                            except OSError:
                                pass
                        fds = []
                        pending_children[pid] = conn
                        _send_frame_fds(conn, {"pid": pid})
                    except Exception as exc:
                        for fd in fds:
                            try:
                                os.close(fd)
                            except OSError:
                                pass
                        try:
                            _send_frame_fds(conn, {"error": str(exc)})
                        except OSError:
                            pass
                        try:
                            conn.close()
                        except OSError:
                            pass
            _reap_all()
    finally:
        for pid in list(pending_children.keys()):
            try:
                os.kill(pid, signal.SIGTERM)
            except OSError:
                pass
        for pid in list(pending_children.keys()):
            try:
                os.waitpid(pid, 0)
            except OSError:
                pass
        sel.close()
        srv.close()
        try:
            os.unlink(sock_path)
        except OSError:
            pass
        try:
            os.unlink(mods_path)
        except OSError:
            pass
    return 0


class _ForkServerProc:
    def __init__(self, layer: str, sock_path: str, proc: Any, life_w: int) -> None:
        self.layer = layer
        self.sock_path = sock_path
        self.proc = proc
        self.life_w = life_w

    def alive(self) -> bool:
        return self.proc.poll() is None and os.path.exists(self.sock_path)

    def stop(self) -> None:
        if self.life_w >= 0:
            try:
                os.close(self.life_w)
            except OSError:
                pass
            self.life_w = -1
        try:
            self.proc.wait(timeout=2.0)
        except Exception:
            try:
                self.proc.kill()
                self.proc.wait(timeout=1.0)
            except Exception:
                pass
        for p in (self.sock_path, f"{self.sock_path}.mods"):
            try:
                os.unlink(p)
            except OSError:
                pass


_ACTIVE_SZ_MANAGERS: set[SubprocZygoteManager] = set()
_SZ_SIG_INSTALLED = False
_SZ_PREV_HANDLERS: dict[int, Any] = {}
_SZ_IN_SIGNAL = False


def _sz_reset_after_fork() -> None:
    global _SZ_SIG_INSTALLED, _SZ_IN_SIGNAL
    _ACTIVE_SZ_MANAGERS.clear()
    _SZ_PREV_HANDLERS.clear()
    _SZ_SIG_INSTALLED = False
    _SZ_IN_SIGNAL = False


if hasattr(os, "register_at_fork"):
    try:
        os.register_at_fork(after_in_child=_sz_reset_after_fork)
    except Exception:
        pass


def _close_all_sz_managers_atexit() -> None:
    my_pid = os.getpid()
    for mgr in list(_ACTIVE_SZ_MANAGERS):
        if mgr._owner_pid == my_pid:
            try:
                mgr.close()
            except Exception:
                pass


atexit.register(_close_all_sz_managers_atexit)


def _sz_signal_cleanup(signum: int, frame: Any) -> None:
    global _SZ_IN_SIGNAL
    if _SZ_IN_SIGNAL:
        return
    _SZ_IN_SIGNAL = True
    my_pid = os.getpid()
    for mgr in list(_ACTIVE_SZ_MANAGERS):
        if mgr._owner_pid == my_pid:
            try:
                mgr.close_for_signal()
            except Exception:
                pass
    prev = _SZ_PREV_HANDLERS.get(signum)
    _SZ_IN_SIGNAL = False
    if callable(prev):
        prev(signum, frame)
        return
    if prev == signal.SIG_IGN:
        return
    os._exit(128 + int(signum))


def _install_sz_signal_handlers() -> None:
    global _SZ_SIG_INSTALLED
    if _SZ_SIG_INSTALLED or os.name != "posix":
        return
    if threading.current_thread() is not threading.main_thread():
        return
    _SZ_SIG_INSTALLED = True
    for sig_name in ("SIGTERM", "SIGHUP"):
        sig = getattr(signal, sig_name, None)
        if sig is None:
            continue
        try:
            prev = signal.getsignal(sig)
            if prev is not _sz_signal_cleanup:
                _SZ_PREV_HANDLERS[int(sig)] = prev
                signal.signal(sig, _sz_signal_cleanup)
        except (OSError, ValueError):
            pass


class SubprocZygoteManager:
    def __init__(
        self,
        root: Path,
        enabled: bool = True,
        prewarm_cexts: list[str] | None = None,
        cov_sources: list[str] | None = None,
    ) -> None:
        self.root = root
        self.enabled = bool(enabled and _IS_POSIX_SUPPORTED)
        self._owner_pid = os.getpid()
        self._prewarm_cexts: list[str] = [str(m).strip() for m in (prewarm_cexts or ()) if str(m).strip()]
        self._cov_sources: list[str] = [str(s).strip() for s in (cov_sources or ()) if str(s).strip()]
        self._allow_project_scripts: bool = True
        self._project_layer_allow_scripts: bool | None = None
        self._dir: str | None = None
        self._layers: dict[str, _ForkServerProc] = {}
        self._sock_seq: int = 0
        self._ctrl_sock_path: str | None = None
        self._ctrl_srv: socket.socket | None = None
        self._ctrl_stop = threading.Event()
        self._ctrl_thread: threading.Thread | None = None
        self._lock = threading.Lock()
        self._base_env_sensitive = {
            k: os.environ.get(k)
            for k in (*_ENV_INTERPRETER_SENSITIVE, *_LOCALE_ENV_KEYS, "PYTHONHASHSEED")
        }

    def _ensure_dir(self) -> str:
        if self._dir is None or not os.path.isdir(self._dir):
            self._dir = tempfile.mkdtemp(prefix=f"ryjin_sz_{os.getpid()}_")
            os.chmod(self._dir, 0o700)
            _ACTIVE_SZ_MANAGERS.add(self)
            _install_sz_signal_handlers()
        return self._dir

    def _ensure_ctrl_sock(self) -> str | None:
        if not self.enabled:
            return None
        if self._ctrl_srv is not None and self._ctrl_sock_path and os.path.exists(self._ctrl_sock_path):
            return self._ctrl_sock_path
        try:
            d = self._ensure_dir()
        except OSError:
            return None
        # Keep AF_UNIX socket basenames short so macOS `sun_path` (104 bytes) never overflows.
        sock_path = os.path.join(d, "c.sock")
        try:
            os.unlink(sock_path)
        except OSError:
            pass
        srv: socket.socket | None = None
        try:
            srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            srv.bind(sock_path)
            os.chmod(sock_path, 0o600)
            srv.listen(32)
            srv.settimeout(0.1)
        except OSError:
            if srv is not None:
                try:
                    srv.close()
                except OSError:
                    pass
            try:
                os.unlink(sock_path)
            except OSError:
                pass
            return None
        self._ctrl_sock_path = sock_path
        self._ctrl_srv = srv
        return sock_path

    def ctrl_fileno(self) -> int | None:
        srv = self._ctrl_srv
        if srv is None:
            return None
        try:
            return srv.fileno()
        except Exception:
            return None

    def _spawn_layer(self, layer: str, allow_project_scripts: bool = True) -> _ForkServerProc | None:
        if not self.enabled:
            return None
        base_layer, no_bc = _split_layer(layer)
        eff_allow_scripts = (
            False if base_layer in ("deps", "deps_hs0", "deps_e", "bare_e") else bool(allow_project_scripts)
        )
        d = self._ensure_dir()
        self._sock_seq += 1
        sock_path = os.path.join(d, f"s{self._sock_seq}.sock")
        life_r, life_w = os.pipe()
        os.set_inheritable(life_r, True)
        cmd = [sys.executable]
        if base_layer == "isolated":
            cmd.append("-I")
        elif base_layer in ("deps_e", "bare_e"):
            cmd.append("-E")
        if no_bc:
            cmd.append("-B")
        cmd.extend([os.path.realpath(__file__), "--server", layer, sock_path, str(life_r), str(self.root)])
        if self._prewarm_cexts:
            cmd.extend(["--prewarm-cexts", json.dumps(self._prewarm_cexts)])
        if self._cov_sources:
            cmd.extend(["--cov-sources", json.dumps(self._cov_sources)])
        if not eff_allow_scripts:
            cmd.append("--no-project-scripts")
        env = {
            k: v
            for k, v in os.environ.items()
            if k not in _INTERNAL_ENV_KEYS and k not in _SERVER_BOOT_STRIP_ENV
        }
        if base_layer == "deps_hs0":
            env["PYTHONHASHSEED"] = "0"
        try:
            proc = _ORIG_POPEN(
                cmd,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                pass_fds=(life_r,),
                env=env,
                cwd=str(self.root),
            )
        except Exception:
            os.close(life_r)
            os.close(life_w)
            return None
        os.close(life_r)
        deadline = time.monotonic() + 5.0
        while time.monotonic() < deadline:
            if os.path.exists(sock_path):
                return _ForkServerProc(layer, sock_path, proc, life_w)
            if proc.poll() is not None:
                os.close(life_w)
                return None
            time.sleep(0.01)
        os.close(life_w)
        try:
            proc.kill()
            proc.wait(timeout=1.0)
        except Exception:
            pass
        return None

    def _ensure_layer_locked(self, layer: str, allow_project_scripts: bool | None = None) -> str | None:
        base_layer, _no_bc = _split_layer(layer)
        if base_layer not in _VALID_BASE_LAYERS:
            return None
        if base_layer in ("deps", "deps_hs0", "deps_e", "bare_e"):
            eff_allow_scripts = False
        else:
            eff_allow_scripts = (
                self._allow_project_scripts if allow_project_scripts is None else bool(allow_project_scripts)
            )
        proc = self._layers.get(layer)
        needs_restart = (
            base_layer == "project"
            and proc is not None
            and self._project_layer_allow_scripts is not None
            and self._project_layer_allow_scripts != eff_allow_scripts
        )
        if proc is None or not proc.alive() or needs_restart:
            if proc is not None:
                proc.stop()
            proc = self._spawn_layer(layer, allow_project_scripts=eff_allow_scripts)
            if proc is None:
                self._layers.pop(layer, None)
                if base_layer == "project":
                    self._project_layer_allow_scripts = None
                return None
            self._layers[layer] = proc
            if base_layer == "project":
                self._project_layer_allow_scripts = eff_allow_scripts
        return proc.sock_path

    def prepare_config(
        self,
        prewarm_cexts: list[str] | None = None,
        subproc_cov: bool = False,
        cov_sources: list[str] | None = None,
    ) -> dict[str, Any]:
        with self._lock:
            if prewarm_cexts is not None:
                self._prewarm_cexts = [str(m).strip() for m in prewarm_cexts if str(m).strip()]
            if cov_sources is not None:
                self._cov_sources = [str(s).strip() for s in cov_sources if str(s).strip()]
            self._allow_project_scripts = not bool(subproc_cov)
            if not self.enabled:
                return {"enabled": False}
            ctrl_sock = self._ensure_ctrl_sock()
            if not ctrl_sock:
                return {"enabled": False}
            return {
                "enabled": True,
                "root": str(self.root),
                "ctrl_sock": ctrl_sock,
                "env_sensitive": dict(self._base_env_sensitive),
                "prewarm_cexts": list(self._prewarm_cexts),
                "subproc_cov": bool(subproc_cov),
            }

    def ensure_started(self) -> dict[str, Any]:
        return self.prepare_config()

    def start_control_loop(self) -> None:
        with self._lock:
            if not self.enabled:
                return
            if self._ctrl_thread is not None and self._ctrl_thread.is_alive():
                return
            self._ensure_ctrl_sock()
            srv = self._ctrl_srv
            if srv is None:
                return
            self._ctrl_stop.clear()

            def _serve_ctrl() -> None:
                while not self._ctrl_stop.is_set():
                    try:
                        conn, _ = srv.accept()
                    except socket.timeout:
                        continue
                    except OSError:
                        break
                    with conn:
                        try:
                            conn.settimeout(6.0)
                            req, _ = _recv_frame_fds(conn)
                            layer = str(req.get("ensure") or "")
                            req_allow_scripts = req.get("allow_project_scripts")
                            with self._lock:
                                sock_p = self._ensure_layer_locked(
                                    layer,
                                    allow_project_scripts=(
                                        None if req_allow_scripts is None else bool(req_allow_scripts)
                                    ),
                                )
                            _send_frame_fds(conn, {"sock": sock_p})
                        except Exception:
                            try:
                                _send_frame_fds(conn, {"sock": None})
                            except OSError:
                                pass

            th = threading.Thread(target=_serve_ctrl, name="ryjin-sz-ctrl", daemon=True)
            self._ctrl_thread = th
            th.start()

    def stop_control_loop(self) -> None:
        self._ctrl_stop.set()
        with self._lock:
            th = self._ctrl_thread
            self._ctrl_thread = None
        if th is not None:
            th.join(timeout=2.0)

    def restart_project_server(self) -> dict[str, Any]:
        with self._lock:
            for layer in list(self._layers.keys()):
                if _split_layer(layer)[0] in ("project", "deps", "deps_hs0", "deps_e"):
                    proc = self._layers.pop(layer, None)
                    if proc is not None:
                        proc.stop()
        return self.prepare_config()

    def close_for_signal(self) -> None:
        if os.getpid() != self._owner_pid:
            return
        self._ctrl_stop.set()
        for proc in list(self._layers.values()):
            if proc.life_w >= 0:
                try:
                    os.close(proc.life_w)
                except OSError:
                    pass
                proc.life_w = -1
            try:
                proc.proc.terminate()
            except Exception:
                pass
            try:
                proc.proc.kill()
            except Exception:
                pass
            for p in (proc.sock_path, f"{proc.sock_path}.mods"):
                try:
                    os.unlink(p)
                except OSError:
                    pass
        self._layers.clear()
        srv = self._ctrl_srv
        self._ctrl_srv = None
        if srv is not None:
            try:
                srv.close()
            except OSError:
                pass
        cpath = self._ctrl_sock_path
        self._ctrl_sock_path = None
        if cpath:
            try:
                os.unlink(cpath)
            except OSError:
                pass
        d = self._dir
        self._dir = None
        if d and os.path.isdir(d):
            shutil.rmtree(d, ignore_errors=True)
        _ACTIVE_SZ_MANAGERS.discard(self)

    def close(self) -> None:
        if os.getpid() != self._owner_pid:
            return
        self.stop_control_loop()
        with self._lock:
            for proc in self._layers.values():
                proc.stop()
            self._layers.clear()
            if self._ctrl_srv is not None:
                try:
                    self._ctrl_srv.close()
                except OSError:
                    pass
                self._ctrl_srv = None
            if self._ctrl_sock_path:
                try:
                    os.unlink(self._ctrl_sock_path)
                except OSError:
                    pass
                self._ctrl_sock_path = None
            if self._dir and os.path.isdir(self._dir):
                shutil.rmtree(self._dir, ignore_errors=True)
                self._dir = None
        _ACTIVE_SZ_MANAGERS.discard(self)


def _request_layer_sock(
    ctrl_sock: str,
    layer: str,
    allow_project_scripts: bool | None = None,
) -> str | None:
    try:
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as cli:
            cli.settimeout(6.0)
            cli.connect(ctrl_sock)
            payload: dict[str, Any] = {"ensure": layer}
            if allow_project_scripts is not None:
                payload["allow_project_scripts"] = bool(allow_project_scripts)
            _send_frame_fds(cli, payload)
            reply, _ = _recv_frame_fds(cli)
            sock_p = reply.get("sock")
            if isinstance(sock_p, str) and os.path.exists(sock_p):
                return sock_p
    except Exception:
        return None
    return None


def _parse_python_command(
    args: Any,
    cwd: Any = None,
    env: Any = None,
) -> tuple[bool, bool, bool, bool, bool, bool, list[str], str, str, list[str]] | None:
    if not isinstance(args, (list, tuple)) or len(args) < 2:
        return None
    exe = args[0]
    if not isinstance(exe, (str, os.PathLike)):
        return None
    exe_s = os.fspath(exe)
    if not isinstance(exe_s, str):
        return None
    eff_cwd = os.fsdecode(os.fspath(cwd)) if cwd is not None else os.getcwd()
    if exe_s != sys.executable:
        base = os.path.basename(exe_s).lower()
        if not base.startswith(("python", "pypy")):
            return None
        try:
            resolved_exe = exe_s
            if not os.path.isabs(resolved_exe) and os.sep not in resolved_exe:
                src_env = os.environ if env is None else env
                raw_path = src_env.get("PATH", os.defpath)
                if not isinstance(raw_path, str):
                    return None
                norm_entries = [
                    p if os.path.isabs(p) else (eff_cwd if not p else os.path.join(eff_cwd, p))
                    for p in raw_path.split(os.pathsep)
                ] if raw_path else []
                found = shutil.which(resolved_exe, path=os.pathsep.join(norm_entries)) if norm_entries else None
                if not found:
                    return None
                resolved_exe = found
            if (
                os.path.realpath(os.path.dirname(os.path.abspath(resolved_exe)))
                != _CURRENT_PY_BIN_DIR
            ):
                return None
            if os.path.realpath(resolved_exe) != _CURRENT_PY_REAL:
                return None
        except OSError:
            return None
    tokens = [os.fspath(a) if isinstance(a, os.PathLike) else a for a in args[1:]]
    if not all(isinstance(t, str) for t in tokens):
        return None

    isolated = False
    ignore_env = False
    unbuffered = False
    dont_write_bytecode = False
    no_user_site = False
    safe_path = False
    warnopts: list[str] = []
    idx = 0
    while idx < len(tokens):
        tok = tokens[idx]
        if tok == "-I":
            isolated = True
            ignore_env = True
            no_user_site = True
            safe_path = True
            idx += 1
        elif tok == "-E":
            ignore_env = True
            idx += 1
        elif tok == "-u":
            unbuffered = True
            idx += 1
        elif tok == "-B":
            dont_write_bytecode = True
            idx += 1
        elif tok == "-s":
            no_user_site = True
            idx += 1
        elif tok == "-P":
            safe_path = True
            idx += 1
        elif tok == "-W":
            if idx + 1 >= len(tokens):
                return None
            warnopts.append(tokens[idx + 1])
            idx += 2
        elif tok.startswith("-W") and len(tok) > 2:
            warnopts.append(tok[2:])
            idx += 1
        elif tok == "-c":
            if idx + 1 >= len(tokens):
                return None
            return (
                isolated,
                ignore_env,
                unbuffered,
                dont_write_bytecode,
                no_user_site,
                safe_path,
                warnopts,
                "c",
                tokens[idx + 1],
                tokens[idx + 2 :],
            )
        elif tok == "-m":
            if idx + 1 >= len(tokens):
                return None
            mod = tokens[idx + 1]
            if mod in _BYPASS_MODULE_NAMES:
                return None
            return (
                isolated,
                ignore_env,
                unbuffered,
                dont_write_bytecode,
                no_user_site,
                safe_path,
                warnopts,
                "m",
                mod,
                tokens[idx + 2 :],
            )
        elif tok.startswith("-"):
            return None
        else:
            cand = tok if os.path.isabs(tok) else os.path.join(eff_cwd, tok)
            if not os.path.isfile(cand):
                return None
            return (
                isolated,
                ignore_env,
                unbuffered,
                dont_write_bytecode,
                no_user_site,
                safe_path,
                warnopts,
                "script",
                tok,
                tokens[idx + 1 :],
            )
    return None


def _fd_from_stdio_spec(spec: Any, is_stdin: bool) -> tuple[int, Any | None, int | None, bool]:
    """Return `(child_fd, parent_pipe_obj, close_in_parent_fd, is_devnull)`."""
    if spec is None:
        return (0 if is_stdin else (1 if is_stdin is False else 2), None, None, False)
    if spec == subprocess.DEVNULL:
        fd = os.open(os.devnull, os.O_RDONLY if is_stdin else os.O_WRONLY)
        return (fd, None, fd, True)
    if spec == subprocess.PIPE:
        r_fd, w_fd = os.pipe()
        if is_stdin:
            return (r_fd, w_fd, r_fd, False)
        return (w_fd, r_fd, w_fd, False)
    if isinstance(spec, int) and spec >= 0:
        return (spec, None, None, False)
    if hasattr(spec, "fileno"):
        try:
            fd = spec.fileno()
            if isinstance(fd, int) and fd >= 0:
                return (fd, None, None, False)
        except Exception:
            pass
    raise ValueError("unsupported stdio spec")


def _called_from_asyncio_subprocess() -> bool:
    """Return True when invoked from asyncio's Unix subprocess transport, which calls os.waitpid(pid)."""
    try:
        frame = sys._getframe(2)
    except (AttributeError, ValueError):
        return False
    for _ in range(4):
        if frame is None:
            break
        code = frame.f_code
        if (
            frame.f_globals.get("__name__") == "asyncio.unix_events"
            or (code.co_name == "_start" and code.co_filename.endswith("unix_events.py"))
        ):
            return True
        frame = frame.f_back
    return False


def _in_running_async_loop() -> bool:
    """Return True when called from an active asyncio or Trio event loop.

    Async subprocess transports expect a direct OS child process (for SIGCHLD /
    waitpid / kqueue reaping) and libraries like blockbuster forbid blocking
    syscalls (getcwd, stat, AF_UNIX connect) on the event loop thread.
    """
    aio = sys.modules.get("asyncio")
    if aio is not None:
        get_loop = getattr(aio, "_get_running_loop", None)
        if callable(get_loop) and get_loop() is not None:
            return True
    trio_run = sys.modules.get("trio._core._run")
    if trio_run is not None:
        ctx = getattr(trio_run, "GLOBAL_RUN_CONTEXT", None)
        if ctx is not None and getattr(ctx, "runner", None) is not None:
            return True
    trio_threads = sys.modules.get("trio._threads")
    if trio_threads is not None:
        ptd = getattr(trio_threads, "PARENT_TASK_DATA", None)
        if ptd is not None and getattr(ptd, "token", None) is not None:
            return True
    return False


class _ZygotePopen(_ORIG_POPEN):
    def __init__(self, args: Any, bufsize: int = -1, executable: Any = None,
                 stdin: Any = None, stdout: Any = None, stderr: Any = None,
                 preexec_fn: Any = None, close_fds: bool = True,
                 shell: bool = False, cwd: Any = None, env: Any = None,
                 universal_newlines: Any = None, startupinfo: Any = None,
                 creationflags: int = 0, restore_signals: bool = True,
                 start_new_session: bool = False, pass_fds: Any = (),
                 *, user: Any = None, group: Any = None, extra_groups: Any = None,
                 encoding: Any = None, errors: Any = None, text: Any = None,
                 umask: int = -1, pipesize: int = -1, process_group: Any = None) -> None:
        cfg = _ACTIVE_CONFIG
        parsed = None if (
            not cfg
            or not cfg.get("enabled")
            or _in_running_async_loop()
            or shell
            or executable is not None
            or preexec_fn is not None
            or not close_fds
            or start_new_session
            or process_group is not None
            or pass_fds
            or user is not None
            or group is not None
            or extra_groups is not None
            or umask != -1
            or pipesize != -1
            or stdout == subprocess.STDOUT
            or _called_from_asyncio_subprocess()
        ) else _parse_python_command(args, cwd=cwd, env=env)

        use_sock: str | None = None
        has_external_pythonpath = False
        external_pp_dirs: list[str] = []
        layer = "isolated"
        if parsed is not None:
            isolated, ignore_env, unbuffered, dont_write_bytecode, no_user_site, safe_path, warnopts, mode, target, extra_args = parsed
            eff_env = dict(os.environ if env is None else env)
            if not all(isinstance(k, str) and isinstance(v, str) for k, v in eff_env.items()):
                parsed = None
            elif no_user_site and not isolated:
                import site as _site

                if getattr(_site, "ENABLE_USER_SITE", False):
                    parsed = None
            if parsed is not None and (no_user_site or safe_path) and not isolated:
                eff_cwd_fl = os.fsdecode(os.fspath(cwd)) if cwd is not None else os.getcwd()
                if _entrypoint_inspects_sys_flags(
                    mode,
                    target,
                    eff_cwd_fl,
                    eff_env,
                    str(cfg.get("root") or ""),
                    ignore_env=ignore_env,
                ):
                    parsed = None
            if parsed is not None:
                sens = cfg.get("env_sensitive") or {}
                if not ignore_env:
                    if (
                        any(eff_env.get(k) != sens.get(k) for k in _ENV_INTERPRETER_SENSITIVE)
                        or not _locale_env_compatible(eff_env, sens)
                    ):
                        parsed = None
                    else:
                        child_hs = eff_env.get("PYTHONHASHSEED")
                        parent_hs = sens.get("PYTHONHASHSEED")
                        if child_hs != parent_hs and child_hs != "0":
                            parsed = None
                if parsed is not None and not isolated and not ignore_env:
                    pp = eff_env.get("PYTHONPATH", "")
                    if pp:
                        eff_cwd = os.fsdecode(os.fspath(cwd)) if cwd is not None else os.getcwd()
                        root_r = os.path.realpath(str(cfg.get("root") or ""))
                        boot_dir = (
                            os.path.realpath(eff_env.get("RYJIN_COV_BOOT_DIR", ""))
                            if eff_env.get("RYJIN_COV_BOOT_DIR")
                            else ""
                        )
                        for part in pp.split(os.pathsep):
                            if not part:
                                continue
                            cand = part if os.path.isabs(part) else os.path.join(eff_cwd, part)
                            pr = os.path.realpath(cand)
                            if pr != boot_dir and pr != root_r and pr != os.path.join(root_r, "src"):
                                has_external_pythonpath = True
                                external_pp_dirs.append(pr)
                if parsed is not None:
                    ctrl_sock = cfg.get("ctrl_sock")
                    if not isinstance(ctrl_sock, str) or not os.path.exists(ctrl_sock):
                        parsed = None
                    else:
                        subproc_cov_active = (
                            eff_env.get("RYJIN_SUBPROC_COV", "0") == "1"
                            or bool(cfg.get("subproc_cov", False))
                        )
                        need_fresh_hash_seed = (
                            isolated
                            or ignore_env
                            or eff_env.get("PYTHONHASHSEED") in (None, "", "random")
                        )
                        eff_cwd_hz = os.fsdecode(os.fspath(cwd)) if cwd is not None else os.getcwd()
                        is_sys_modules_probe, needs_direct_spawn = _entrypoint_hazards(
                            mode,
                            target,
                            eff_cwd_hz,
                            eff_env,
                            str(cfg.get("root") or ""),
                            isolated=isolated,
                            ignore_env=ignore_env,
                            need_fresh_hash_seed=need_fresh_hash_seed,
                        )
                        if needs_direct_spawn or (
                            is_sys_modules_probe and not (ignore_env and subproc_cov_active)
                        ):
                            parsed = None
                        else:
                            want_no_bc = bool(
                                dont_write_bytecode
                                or ((not isolated and not ignore_env) and eff_env.get("PYTHONDONTWRITEBYTECODE"))
                            )
                            if isolated:
                                base_layer = "isolated"
                            elif is_sys_modules_probe and ignore_env:
                                base_layer = "bare_e"
                            elif ignore_env:
                                base_layer = "deps_e"
                            elif (
                                eff_env.get("PYTHONHASHSEED") == "0"
                                and sens.get("PYTHONHASHSEED") != "0"
                            ):
                                base_layer = "deps_hs0"
                            else:
                                base_layer = "deps"
                            layer = f"{base_layer}_b" if want_no_bc else base_layer
                            use_sock = _request_layer_sock(
                                ctrl_sock,
                                layer,
                                allow_project_scripts=False,
                            )
                            if not use_sock or (
                                external_pp_dirs
                                and _external_dirs_shadow_loaded(external_pp_dirs, _get_layer_loaded_mods(use_sock))
                            ):
                                parsed = None
                                use_sock = None

        if parsed is None or use_sock is None:
            super().__init__(
                args, bufsize=bufsize, executable=executable, stdin=stdin, stdout=stdout,
                stderr=stderr, preexec_fn=preexec_fn, close_fds=close_fds, shell=shell,
                cwd=cwd, env=env, universal_newlines=universal_newlines,
                startupinfo=startupinfo, creationflags=creationflags,
                restore_signals=restore_signals, start_new_session=start_new_session,
                pass_fds=pass_fds, user=user, group=group, extra_groups=extra_groups,
                encoding=encoding, errors=errors, text=text, umask=umask,
                pipesize=pipesize, process_group=process_group,
            )
            return

        isolated, ignore_env, unbuffered, dont_write_bytecode, no_user_site, safe_path, warnopts, mode, target, extra_args = parsed
        eff_env = {k: v for k, v in (os.environ if env is None else env).items() if k not in _INTERNAL_ENV_KEYS}
        rlimit_nofile: list[int] | None = None
        try:
            import resource as _resource

            soft, hard = _resource.getrlimit(_resource.RLIMIT_NOFILE)
            rlimit_nofile = [int(soft), int(hard)]
        except Exception:
            rlimit_nofile = None
        child_fds: list[int] = []
        close_after: list[int] = []
        parent_in_fd: int | None = None
        parent_out_fd: int | None = None
        parent_err_fd: int | None = None
        sock: socket.socket | None = None
        try:
            in_fd, pin, c_in, _ = _fd_from_stdio_spec(0 if stdin is None else stdin, True)
            out_fd, pout, c_out, _ = _fd_from_stdio_spec(1 if stdout is None else stdout, False)
            if stderr == subprocess.STDOUT:
                err_fd, perr, c_err = out_fd, None, None
            else:
                err_fd, perr, c_err, _ = _fd_from_stdio_spec(2 if stderr is None else stderr, False)
            child_fds = [in_fd, out_fd, err_fd]
            for cfd in (c_in, c_out, c_err):
                if cfd is not None:
                    close_after.append(cfd)
            parent_in_fd, parent_out_fd, parent_err_fd = pin, pout, perr

            sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            sock.settimeout(5.0)
            sock.connect(use_sock)
            req = {
                "mode": mode,
                "target": target,
                "args": extra_args,
                "orig_argv": [os.fsdecode(os.fspath(a)) for a in args],
                "cwd": os.fsdecode(os.fspath(cwd)) if cwd is not None else os.getcwd(),
                "umask": _read_current_umask(),
                "root_dir": str(cfg.get("root") or ""),
                "env": eff_env,
                "layer": layer,
                "ignore_env": ignore_env,
                "no_user_site": no_user_site,
                "safe_path": safe_path,
                "unbuffered": unbuffered,
                "dont_write_bytecode": dont_write_bytecode,
                "warnopts": warnopts,
                "has_external_pythonpath": has_external_pythonpath,
                "rlimit_nofile": rlimit_nofile,
                "cov_spool_dir": os.environ.get("RYJIN_COV_SPOOL_DIR", ""),
                "cov_src_root": os.environ.get("RYJIN_COV_SRC_ROOT", ""),
                "subproc_cov": os.environ.get("RYJIN_SUBPROC_COV", "0") == "1",
                "subproc_branch": os.environ.get("RYJIN_SUBPROC_COV_BRANCH", "0") == "1",
                "cov_paths_json": os.environ.get("RYJIN_COV_PATHS_JSON", ""),
                "cov_ml_cache_dir": os.environ.get("RYJIN_COV_ML_CACHE_DIR", ""),
                "cov_rel_prefixes_json": os.environ.get("RYJIN_COV_REL_PREFIXES_JSON", ""),
                "cov_explicit_targets_json": os.environ.get("RYJIN_COV_EXPLICIT_TARGETS_JSON", ""),
                "active_test_file": os.environ.get("RYJIN_ACTIVE_TEST_FILE", ""),
                "force_settrace": os.environ.get("RYJIN_FORCE_SETTRACE", "0") == "1",
            }
            _send_frame_fds(sock, req, child_fds)
            for cfd in close_after:
                try:
                    os.close(cfd)
                except OSError:
                    pass
            close_after.clear()
            reply, _ = _recv_frame_fds(sock)
            if "pid" not in reply:
                raise OSError(reply.get("error", "zygote launch failed"))
            sock.settimeout(None)
        except Exception:
            for fd in (*close_after, parent_in_fd, parent_out_fd, parent_err_fd):
                if fd is not None:
                    try:
                        os.close(fd)
                    except OSError:
                        pass
            if sock is not None:
                try:
                    sock.close()
                except OSError:
                    pass
            super().__init__(
                args, bufsize=bufsize, executable=executable, stdin=stdin, stdout=stdout,
                stderr=stderr, preexec_fn=preexec_fn, close_fds=close_fds, shell=shell,
                cwd=cwd, env=env, universal_newlines=universal_newlines,
                startupinfo=startupinfo, creationflags=creationflags,
                restore_signals=restore_signals, start_new_session=start_new_session,
                pass_fds=pass_fds, user=user, group=group, extra_groups=extra_groups,
                encoding=encoding, errors=errors, text=text, umask=umask,
                pipesize=pipesize, process_group=process_group,
            )
            return

        self._zygote_sock: socket.socket | None = sock
        self._zygote_mode = True
        self._child_created = True
        self._communication_started = False
        self._waitpid_lock = threading.Lock()
        self._closed_child_pipe_fds = True
        self._input = None
        self._sigint_wait_secs = 0.25
        self.args = args
        self.pid = int(reply["pid"])
        self.returncode = None
        self.universal_newlines = bool(universal_newlines)
        self.encoding = encoding
        self.errors = errors
        self.text_mode = bool(text or universal_newlines or encoding or errors)
        if self.text_mode:
            enc = encoding or "locale"
            self.stdin = open(parent_in_fd, "w", buffering=bufsize, encoding=enc, errors=errors) if parent_in_fd is not None else None
            self.stdout = open(parent_out_fd, "r", buffering=bufsize, encoding=enc, errors=errors) if parent_out_fd is not None else None
            self.stderr = open(parent_err_fd, "r", buffering=bufsize, encoding=enc, errors=errors) if parent_err_fd is not None else None
        else:
            self.stdin = open(parent_in_fd, "wb", buffering=bufsize) if parent_in_fd is not None else None
            self.stdout = open(parent_out_fd, "rb", buffering=bufsize) if parent_out_fd is not None else None
            self.stderr = open(parent_err_fd, "rb", buffering=bufsize) if parent_err_fd is not None else None

    def _poll_zygote(self, timeout: float | None = None) -> int | None:
        if self.returncode is not None:
            return self.returncode
        sock = getattr(self, "_zygote_sock", None)
        if sock is None:
            return self.returncode
        wait_t = 0.0 if timeout is None else max(0.0, timeout)
        sel = None
        try:
            if wait_t == 0.0:
                try:
                    evs = select.select([sock], [], [], 0.0)[0]
                except ValueError:
                    sel = selectors.DefaultSelector()
                    sel.register(sock, selectors.EVENT_READ)
                    evs = sel.select(timeout=0.0)
            else:
                sel = selectors.DefaultSelector()
                sel.register(sock, selectors.EVENT_READ)
                evs = sel.select(timeout=wait_t)
            if not evs:
                return None
            msg, _ = _recv_frame_fds(sock)
            self.returncode = int(msg.get("exit_code", 1))
        except Exception:
            if self.returncode is None:
                self.returncode = -1
        finally:
            if sel is not None:
                sel.close()
        if self.returncode is not None:
            try:
                sock.close()
            except OSError:
                pass
            self._zygote_sock = None
        return self.returncode

    def _internal_poll(self, *args: Any, **kwargs: Any) -> Any:
        if not getattr(self, "_zygote_mode", False):
            return super()._internal_poll(*args, **kwargs)
        return self._poll_zygote(timeout=0.0)

    def poll(self) -> int | None:
        if not getattr(self, "_zygote_mode", False):
            return super().poll()
        return self._poll_zygote(timeout=0.0)

    def wait(self, timeout: float | None = None) -> int:
        if not getattr(self, "_zygote_mode", False):
            return super().wait(timeout=timeout)
        if self.returncode is not None:
            return self.returncode
        deadline = None if timeout is None else (time.monotonic() + max(0.0, timeout))
        while self.returncode is None:
            rem = None if deadline is None else max(0.0, deadline - time.monotonic())
            if deadline is not None and rem <= 0.0:
                raise subprocess.TimeoutExpired(self.args, timeout)
            rc = self._poll_zygote(timeout=0.5 if rem is None else min(rem, 0.5))
            if rc is not None:
                return rc
        return self.returncode

    def send_signal(self, sig: int) -> None:
        if not getattr(self, "_zygote_mode", False):
            super().send_signal(sig)
            return
        if self.returncode is None:
            try:
                os.kill(self.pid, sig)
            except ProcessLookupError:
                pass

    def communicate(self, input: Any = None, timeout: float | None = None) -> tuple[Any, Any]:
        if not getattr(self, "_zygote_mode", False):
            return super().communicate(input=input, timeout=timeout)
        deadline = None if timeout is None else (time.monotonic() + max(0.0, timeout))
        in_data = b""
        if input is not None:
            if isinstance(input, str):
                in_data = input.encode(self.encoding or "utf-8", self.errors or "strict")
            else:
                in_data = bytes(input)
        in_view = memoryview(in_data)
        in_off = 0
        out_chunks: list[bytes] = []
        err_chunks: list[bytes] = []

        sel = selectors.DefaultSelector()
        in_fd = self.stdin.fileno() if self.stdin is not None else -1
        out_fd = self.stdout.fileno() if self.stdout is not None else -1
        err_fd = self.stderr.fileno() if self.stderr is not None else -1

        try:
            if in_fd >= 0:
                if in_data:
                    os.set_blocking(in_fd, False)
                    sel.register(in_fd, selectors.EVENT_WRITE, "stdin")
                else:
                    self.stdin.close()
                    self.stdin = None
            if out_fd >= 0:
                os.set_blocking(out_fd, False)
                sel.register(out_fd, selectors.EVENT_READ, "stdout")
            if err_fd >= 0:
                os.set_blocking(err_fd, False)
                sel.register(err_fd, selectors.EVENT_READ, "stderr")

            while sel.get_map():
                rem = None if deadline is None else max(0.0, deadline - time.monotonic())
                if deadline is not None and rem <= 0.0:
                    raise subprocess.TimeoutExpired(
                        self.args,
                        timeout,
                        output=self._decode_buf(out_chunks) if self.stdout is not None else None,
                        stderr=self._decode_buf(err_chunks) if self.stderr is not None else None,
                    )
                for key, _mask in sel.select(timeout=rem):
                    role = key.data
                    if role == "stdin":
                        try:
                            n = os.write(key.fd, in_view[in_off : in_off + 65536])
                            in_off += n
                            if in_off >= len(in_view):
                                sel.unregister(key.fd)
                                self.stdin.close()
                                self.stdin = None
                        except BlockingIOError:
                            continue
                        except BrokenPipeError:
                            sel.unregister(key.fd)
                            self.stdin.close()
                            self.stdin = None
                    elif role == "stdout":
                        try:
                            chunk = os.read(key.fd, 65536)
                        except BlockingIOError:
                            continue
                        if not chunk:
                            sel.unregister(key.fd)
                            self.stdout.close()
                            self.stdout = None
                        else:
                            out_chunks.append(chunk)
                    elif role == "stderr":
                        try:
                            chunk = os.read(key.fd, 65536)
                        except BlockingIOError:
                            continue
                        if not chunk:
                            sel.unregister(key.fd)
                            self.stderr.close()
                            self.stderr = None
                        else:
                            err_chunks.append(chunk)
            rem = None if deadline is None else max(0.0, deadline - time.monotonic())
            self.wait(timeout=rem)
        finally:
            sel.close()

        out_res = self._decode_buf(out_chunks) if out_fd >= 0 else None
        err_res = self._decode_buf(err_chunks) if err_fd >= 0 else None
        return (out_res, err_res)

    def _decode_buf(self, chunks: list[bytes]) -> Any:
        raw = b"".join(chunks)
        if self.text_mode:
            return raw.decode(self.encoding or "utf-8", self.errors or "strict").replace("\r\n", "\n").replace("\r", "\n")
        return raw


def install_popen_hook(config: dict[str, Any] | None) -> None:
    global _ACTIVE_CONFIG, _INSTALLED
    if not _IS_POSIX_SUPPORTED:
        return
    _ACTIVE_CONFIG = config
    if config and config.get("enabled"):
        if not _INSTALLED:
            subprocess.Popen = _ZygotePopen  # type: ignore[misc]
            _INSTALLED = True
    elif _INSTALLED:
        subprocess.Popen = _ORIG_POPEN  # type: ignore[misc]
        _INSTALLED = False


if __name__ == "__main__" and len(sys.argv) >= 6 and sys.argv[1] == "--server":
    _cli_prewarm: list[str] = []
    _cli_cov_sources: list[str] = []
    _cli_allow_scripts = True
    _arg_i = 6
    while _arg_i < len(sys.argv):
        _tok = sys.argv[_arg_i]
        if _tok == "--prewarm-cexts" and _arg_i + 1 < len(sys.argv):
            try:
                _parsed_pw = json.loads(sys.argv[_arg_i + 1])
                if isinstance(_parsed_pw, list):
                    _cli_prewarm = [str(x) for x in _parsed_pw if isinstance(x, str) and x.strip()]
            except Exception:
                _cli_prewarm = []
            _arg_i += 2
        elif _tok == "--cov-sources" and _arg_i + 1 < len(sys.argv):
            try:
                _parsed_cs = json.loads(sys.argv[_arg_i + 1])
                if isinstance(_parsed_cs, list):
                    _cli_cov_sources = [str(x) for x in _parsed_cs if isinstance(x, str) and x.strip()]
            except Exception:
                _cli_cov_sources = []
            _arg_i += 2
        elif _tok == "--no-project-scripts":
            _cli_allow_scripts = False
            _arg_i += 1
        else:
            _arg_i += 1
    sys.exit(
        _server_main(
            sys.argv[2],
            sys.argv[3],
            int(sys.argv[4]),
            sys.argv[5],
            prewarm_cexts=_cli_prewarm,
            allow_project_scripts=_cli_allow_scripts,
            cov_sources=_cli_cov_sources,
        )
    )
