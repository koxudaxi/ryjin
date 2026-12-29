"""Opt-in hermetic per-file test capsule recorder for `--replay-cache`.

Records executed `(rel_path, qualname)` symbols, touched modules, non-Python
data reads, hermeticity status (rejecting workspace writes outside cache/basetemp),
and exact line/branch coverage slices without adding an extra `sys.monitoring` tool ID.
"""

from __future__ import annotations

import ast
import builtins
import hashlib
import io
import os
import shutil
import stat
import subprocess
import sys
import threading
import types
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


def _strip_win_verbatim(path_str: str) -> str:
    if os.name == "nt":
        if path_str.startswith("\\\\?\\UNC\\"):
            return "\\\\" + path_str[8:]
        if path_str.startswith("\\\\?\\"):
            return path_str[4:]
    return path_str


def _resolve_real_with_tail(path_str: str) -> str:
    cur = os.path.abspath(path_str)
    tail: list[str] = []
    while True:
        if os.path.lexists(cur):
            real = _strip_win_verbatim(os.path.realpath(cur))
            if tail:
                return os.path.normpath(os.path.join(real, *reversed(tail)))
            return real
        parent, name = os.path.split(cur)
        if not name or parent == cur:
            return _strip_win_verbatim(os.path.realpath(path_str))
        tail.append(name)
        cur = parent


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


_STATIC_NON_HERMETIC_CACHE: dict[tuple[str, int, int], tuple[frozenset[str], bool]] = {}
_STATIC_SUBPROC_NAMES = frozenset({
    "subprocess",
    "Popen",
    "create_subprocess_exec",
    "create_subprocess_shell",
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


def _analyze_file_partial_safety(file_path: str) -> tuple[frozenset[str], bool]:
    """Return `(static_non_hermetic_defs, allows_partial_replay)` for `file_path`."""
    file_path = os.path.normpath(file_path)
    try:
        st = os.stat(file_path)
        key = (file_path, int(st.st_size), int(st.st_mtime_ns))
    except OSError:
        return frozenset(), False
    cached = _STATIC_NON_HERMETIC_CACHE.get(key)
    if cached is not None:
        return cached
    try:
        with open(file_path, "rb") as fh:
            tree = ast.parse(fh.read(), filename=file_path)
    except Exception:
        return frozenset(), False

    os_aliases: set[str] = set()
    sys_aliases: set[str] = set()
    sys_mod_aliases: set[str] = set()
    module_names: set[str] = set()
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
        result = (frozenset(), False)
        _STATIC_NON_HERMETIC_CACHE[key] = result
        return result

    def _scan_body(body: list[ast.stmt]) -> tuple[bool, bool, set[str]]:
        direct_bad = False
        mutates_mod = False
        callees: set[str] = set()
        stack: list[ast.AST] = list(body)
        while stack:
            cur = stack.pop()
            if isinstance(cur, ast.Global):
                mutates_mod = True
            elif isinstance(cur, ast.Import):
                if any(a.name == "subprocess" or a.name.startswith("subprocess.") for a in cur.names):
                    direct_bad = True
            elif isinstance(cur, ast.ImportFrom):
                mod = cur.module or ""
                if (
                    mod == "subprocess"
                    or mod.startswith("subprocess.")
                    or any(a.name in _STATIC_SUBPROC_NAMES for a in cur.names)
                ):
                    direct_bad = True
                elif mod == "os" and any(a.name == "system" for a in cur.names):
                    direct_bad = True
            elif isinstance(cur, ast.Name) and cur.id in _STATIC_SUBPROC_NAMES:
                direct_bad = True
            elif isinstance(cur, ast.Attribute) and cur.attr in _STATIC_SUBPROC_NAMES:
                direct_bad = True
            elif isinstance(cur, (ast.Assign, ast.AugAssign, ast.AnnAssign, ast.Delete)):
                tgts: list[ast.AST] = []
                if isinstance(cur, ast.Assign):
                    tgts.extend(cur.targets)
                elif isinstance(cur, ast.Delete):
                    tgts.extend(cur.targets)
                else:
                    tgts.append(cur.target)
                for tgt in tgts:
                    if (
                        isinstance(tgt, (ast.Subscript, ast.Attribute))
                        and isinstance(tgt.value, ast.Name)
                        and tgt.value.id in module_names
                    ):
                        mutates_mod = True
                    elif (
                        isinstance(tgt, ast.Subscript)
                        and isinstance(tgt.value, ast.Attribute)
                        and isinstance(tgt.value.value, ast.Name)
                        and (
                            (tgt.value.value.id in os_aliases and tgt.value.attr == "environ")
                            or (tgt.value.value.id in sys_mod_aliases and tgt.value.attr == "modules")
                        )
                    ):
                        mutates_mod = True
            elif isinstance(cur, ast.Call):
                fn = cur.func
                if isinstance(fn, ast.Name):
                    if fn.id in sys_aliases:
                        direct_bad = True
                    else:
                        callees.add(fn.id)
                elif isinstance(fn, ast.Attribute):
                    if isinstance(fn.value, ast.Name):
                        if fn.value.id in os_aliases and fn.attr == "system":
                            direct_bad = True
                        elif fn.value.id in module_names and fn.attr in _MUTATING_METHODS:
                            mutates_mod = True
                        elif fn.value.id in ("self", "cls"):
                            callees.add(fn.attr)
                    elif (
                        isinstance(fn.value, ast.Attribute)
                        and isinstance(fn.value.value, ast.Name)
                        and (
                            (fn.value.value.id in os_aliases and fn.value.attr == "environ")
                            or (fn.value.value.id in sys_mod_aliases and fn.value.attr == "modules")
                        )
                        and fn.attr in _MUTATING_METHODS
                    ):
                        mutates_mod = True
            if not isinstance(cur, ast.ClassDef):
                stack.extend(ast.iter_child_nodes(cur))
        return direct_bad, mutates_mod, callees

    defs_info: dict[str, tuple[bool, bool, set[str], str | None]] = {}
    for node in tree.body:
        if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)):
            db, mm, cal = _scan_body(node.body)
            defs_info[node.name] = (db, mm, cal, None)
        elif isinstance(node, ast.ClassDef):
            for child in node.body:
                if isinstance(child, (ast.FunctionDef, ast.AsyncFunctionDef)):
                    db, mm, cal = _scan_body(child.body)
                    defs_info[f"{node.name}.{child.name}"] = (db, mm, cal, node.name)

    bad: set[str] = {k for k, (db, _, _, _) in defs_info.items() if db}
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
                    bad.add(k)
                    changed = True
                if k not in mut_keys and resolved in mut_keys:
                    mut_keys.add(k)
                    changed = True

    if mut_keys:
        result = (frozenset(), False)
    else:
        result = (frozenset(bad), True)
    _STATIC_NON_HERMETIC_CACHE[key] = result
    return result


def file_allows_partial_replay(file_path: str) -> bool:
    return _analyze_file_partial_safety(file_path)[1]


def find_static_non_hermetic_nodeids(
    file_path: str,
    all_items: Sequence[Any],
    indices: Sequence[int],
) -> set[str]:
    """Return nodeids from `indices` whose test function statically invokes subprocess or os.system."""
    bad_defs, allows_partial = _analyze_file_partial_safety(file_path)
    if not allows_partial or not bad_defs:
        return set()
    matched: set[str] = set()
    for idx in indices:
        it = all_items[idx]
        cls_obj = getattr(it, "cls", None)
        cls_name = cls_obj.__name__ if cls_obj is not None else None
        orig = getattr(it, "originalname", None) or str(getattr(it, "name", "")).split("[", 1)[0]
        if (cls_name is not None and f"{cls_name}.{orig}" in bad_defs) or orig in bad_defs:
            matched.add(it.nodeid)
    return matched


class CapsuleReplayRecorder:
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
        self.touched_modules: set[str] = {test_file}
        self.cap_cov: dict[str, set[int]] = {}
        self.cap_branches: dict[str, set[tuple[int, int]]] = {}
        self.data_reads: dict[str, dict[str, Any]] = {}
        self.used_binaries: dict[str, dict[str, Any]] = {}
        self.hermetic = True
        self.is_partial_slice = bool(is_partial_slice)
        self.excluded_live_nodes: set[str] = set(excluded_live_nodes or ())
        self.non_hermetic_nodes: set[str] = set()
        self.file_poisoned = False
        self._current_nodeid: str | None = None
        self._current_thread_id: int | None = None
        self._attr_to_node = False
        self._paused = False
        self._in_shared_fixture = False
        self._orig_builtin_open: Any = None
        self._orig_io_open: Any = None
        self._orig_os_open: Any = None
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

    def set_active_node(self, nodeid: str | None, *, attributable: bool = False) -> None:
        if self._paused and not self._in_shared_fixture:
            return
        self._current_nodeid = nodeid
        self._current_thread_id = threading.get_ident() if (nodeid and attributable) else None
        self._attr_to_node = bool(nodeid and attributable)

    def add_excluded_live_nodes(self, nodeids: Sequence[str]) -> None:
        if nodeids:
            self.excluded_live_nodes.update(nodeids)

    def _mark_non_hermetic(self) -> None:
        if self._in_shared_fixture:
            self.hermetic = False
            self.file_poisoned = True
            return
        if self._paused:
            return
        self.hermetic = False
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
            self.cov_ctrl._replay_observer = self._saved_observer

    def resume(self) -> None:
        """Resume per-item recording after a live item completes."""
        if not self._paused:
            return
        self._paused = False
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
                cached = os.path.isfile(os.path.join(cur, "pyvenv.cfg"))
                self._venv_root_cache[cur] = cached
            if cached:
                return True
        return False

    def _is_inside_writable_temp(self, real: str) -> bool:
        real_cmp = _path_cmp_key(real)
        if self.basetemp_cmp and self.basetemp_pre_cmp:
            if real_cmp == self.basetemp_cmp or real_cmp.startswith(self.basetemp_pre_cmp):
                return True
        if not real_cmp.startswith(self.root_prefix_cmp):
            return False
        rel = real[len(self.root_prefix) :].replace("\\", "/")
        parts = rel.split("/")
        return any(p in (".ryjin_cache", ".pytest_cache", "__pycache__") for p in parts)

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
            if not os.path.isfile(exe_cand):
                return False
        else:
            found = shutil.which(exe_raw, path=search_path)
            if not found:
                return False
            exe_cand = _resolve_real_with_tail(found)
        exe_real = _resolve_real_with_tail(exe_cand)
        if not self._bin_name_allowed(exe_real):
            return False

        open_fn = self._orig_builtin_open or builtins.open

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
            if _path_cmp_key(real_v).startswith(self.root_prefix_cmp) and os.path.lexists(real_v):
                return not self._is_inside_writable_temp(real_v)
            return False

        def _audit_config_path(cfg_raw: str) -> bool:
            if not cfg_raw:
                return False
            cfg_real = _resolve_arg_path(cfg_raw)
            try:
                st_cfg = os.stat(cfg_real)
            except OSError:
                return False
            if not stat.S_ISREG(st_cfg.st_mode):
                return False
            if _path_cmp_key(cfg_real).startswith(self.root_prefix_cmp):
                prev_h = self.hermetic
                self._inspect_open(cfg_real, "r")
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
                if self._is_inside_writable_temp(target_real):
                    return True
                return False
            cur = os.path.dirname(target_real)
            while True:
                cur_cmp = _path_cmp_key(cur)
                if cur_cmp == _path_cmp_key(self.root_real) or not cur_cmp.startswith(self.root_prefix_cmp):
                    break
                for cfg_name in ("ruff.toml", ".ruff.toml", "pyproject.toml"):
                    cand = os.path.join(cur, cfg_name)
                    if os.path.isfile(cand):
                        prev_h = self.hermetic
                        self._inspect_open(cand, "r")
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
                if not has_stdin_dash or i + 1 >= len(rest):
                    return False
                if not _audit_stdin_filename(rest[i + 1]):
                    return False
                i += 2
                continue
            if tok.startswith("--stdin-filename="):
                if not has_stdin_dash:
                    return False
                if not _audit_stdin_filename(tok.split("=", 1)[1]):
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
            st = os.stat(exe_real)
            if not stat.S_ISREG(st.st_mode):
                return False
            size = int(st.st_size)
            mtime_ns = int(st.st_mtime_ns)
            cache_key = (exe_real, size, mtime_ns)
            digest = _BINARY_HASH_CACHE.get(cache_key)
            if digest is None:
                with open_fn(exe_real, "rb") as fh:
                    digest = _hash_bytes(fh.read())
                _BINARY_HASH_CACHE[cache_key] = digest
        except OSError:
            return False

        self.used_binaries[exe_real] = {
            "path": exe_real,
            "size": size,
            "mtime_ns": mtime_ns,
            "blake3": digest,
        }
        return True

    def _inspect_open(self, file_arg: Any, mode: Any) -> None:
        if self._paused and not self._in_shared_fixture:
            return
        if not isinstance(file_arg, (str, bytes, os.PathLike)):
            return
        try:
            raw = os.fsdecode(file_arg)
        except Exception:
            return
        if not raw:
            return
        real = _resolve_real_with_tail(raw)
        if not _path_cmp_key(real).startswith(self.root_prefix_cmp):
            return
        is_write = isinstance(mode, str) and any(ch in mode for ch in ("w", "a", "x", "+"))
        if is_write:
            if not self._is_inside_writable_temp(real):
                self._mark_non_hermetic()
            return
        if raw.endswith((".py", ".pyc", ".pyo")):
            rel_check = real[len(self.root_prefix) :].replace("\\", "/")
            if not (rel_check == "tests/data" or rel_check.startswith("tests/data/")):
                return
        if self._is_inside_writable_temp(real):
            return
        rel = real[len(self.root_prefix) :].replace("\\", "/")
        if self._is_inside_venv_or_pkg_metadata(rel):
            return
        if rel in self.data_reads:
            return
        try:
            st = os.stat(raw)
            if stat.S_ISDIR(st.st_mode):
                return
            if not stat.S_ISREG(st.st_mode):
                self._mark_non_hermetic()
                return
            open_fn = self._orig_builtin_open or builtins.open
            with open_fn(raw, "rb") as f:
                digest = _hash_bytes(f.read())
            self.data_reads[rel] = {
                "rel_path": rel,
                "size": int(st.st_size),
                "mtime_ns": int(st.st_mtime_ns),
                "blake3": digest,
            }
        except FileNotFoundError:
            self.data_reads[rel] = {
                "rel_path": rel,
                "size": 0,
                "mtime_ns": 0,
                "blake3": "missing",
            }
        except OSError:
            self._mark_non_hermetic()

    def _on_code_start(self, code: types.CodeType, rel: str) -> None:
        if not rel:
            return
        if (
            not rel.endswith(".py")
            or rel == "tests/data"
            or rel.startswith("tests/data/")
        ):
            self._inspect_open(os.path.join(self.root_real, rel), "r")
            return
        self.touched_modules.add(rel)
        qn = getattr(code, "co_qualname", None) or getattr(code, "co_name", "")
        if not qn or qn == "<module>":
            return
        if ".<locals>." in qn:
            qn = qn.split(".<locals>.", 1)[0]
        if qn and not qn.startswith("<"):
            self.touched_symbols.add((rel, qn))

    def __enter__(self) -> CapsuleReplayRecorder:
        self._orig_builtin_open = builtins.open
        self._orig_io_open = io.open
        self._orig_os_open = os.open
        inspect_open = self._inspect_open
        orig_bo = self._orig_builtin_open
        orig_io = self._orig_io_open
        orig_os_open = self._orig_os_open
        write_flags = os.O_WRONLY | os.O_RDWR | os.O_CREAT | os.O_TRUNC | os.O_APPEND

        def _wrap_bo(file: Any, mode: str = "r", *args: Any, **kwargs: Any) -> Any:
            inspect_open(file, mode)
            return orig_bo(file, mode, *args, **kwargs)

        def _wrap_io(file: Any, mode: str = "r", *args: Any, **kwargs: Any) -> Any:
            inspect_open(file, mode)
            return orig_io(file, mode, *args, **kwargs)

        def _wrap_os_open(path: Any, flags: int, *args: Any, **kwargs: Any) -> int:
            mode_str = "w" if (flags & write_flags) else "r"
            dir_fd = kwargs.get("dir_fd")
            if dir_fd is not None:
                try:
                    raw_p = os.fsdecode(path)
                except Exception:
                    raw_p = ""
                if not raw_p:
                    self._mark_non_hermetic()
                elif os.path.isabs(raw_p):
                    inspect_open(path, mode_str)
                else:
                    base_dir = _resolve_dir_fd_path(dir_fd)
                    if base_dir is not None:
                        inspect_open(os.path.join(base_dir, raw_p), mode_str)
                    else:
                        self._mark_non_hermetic()
            else:
                inspect_open(path, mode_str)
            return orig_os_open(path, flags, *args, **kwargs)

        builtins.open = _wrap_bo  # type: ignore[assignment]
        io.open = _wrap_io  # type: ignore[assignment]
        os.open = _wrap_os_open  # type: ignore[assignment]
        self._orig_popen = subprocess.Popen
        self._orig_os_system = os.system
        orig_popen = self._orig_popen
        orig_system = self._orig_os_system
        rec_self = self

        class _HermeticGuardPopen(orig_popen):  # type: ignore[misc,valid-type]
            def __init__(self, *args: Any, **kwargs: Any) -> None:
                if not rec_self._audit_allowed_popen(args, kwargs):
                    rec_self._mark_non_hermetic()
                super().__init__(*args, **kwargs)

        def _wrap_system(cmd: Any) -> int:
            rec_self._mark_non_hermetic()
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
                    is_shared = getattr(fdef_self, "scope", "function") != "function"
                    prev_attr = rec_self._attr_to_node
                    prev_shared = rec_self._in_shared_fixture
                    if is_shared:
                        rec_self._attr_to_node = False
                        rec_self._in_shared_fixture = True
                    try:
                        return orig_exec(fdef_self, request)
                    except BaseException:
                        if is_shared:
                            rec_self.hermetic = False
                            rec_self.file_poisoned = True
                        raise
                    finally:
                        rec_self._attr_to_node = prev_attr
                        rec_self._in_shared_fixture = prev_shared

                def _wrap_fdef_finish(fdef_self: Any, request: Any) -> Any:
                    is_shared = getattr(fdef_self, "scope", "function") != "function"
                    prev_attr = rec_self._attr_to_node
                    prev_shared = rec_self._in_shared_fixture
                    if is_shared:
                        rec_self._attr_to_node = False
                        rec_self._in_shared_fixture = True
                    try:
                        return orig_fin(fdef_self, request)
                    except BaseException:
                        if is_shared:
                            rec_self.hermetic = False
                            rec_self.file_poisoned = True
                        raise
                    finally:
                        rec_self._attr_to_node = prev_attr
                        rec_self._in_shared_fixture = prev_shared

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
                    # Restart events strictly at capsule boundaries during replay recording.
                    mon.restart_events()
                except Exception:
                    pass
        return self

    def __exit__(self, *_: Any) -> None:
        if self._orig_builtin_open is not None:
            builtins.open = self._orig_builtin_open
            self._orig_builtin_open = None
        if self._orig_io_open is not None:
            io.open = self._orig_io_open
            self._orig_io_open = None
        if self._orig_os_open is not None:
            os.open = self._orig_os_open
            self._orig_os_open = None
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
            "touched_symbols": sorted([a, b] for (a, b) in self.touched_symbols),
            "touched_modules": sorted(self.touched_modules),
            "data_reads": [self.data_reads[k] for k in sorted(self.data_reads)],
            "used_binaries": [self.used_binaries[k] for k in sorted(self.used_binaries)],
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
