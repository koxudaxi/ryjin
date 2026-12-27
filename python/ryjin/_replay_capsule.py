"""Opt-in hermetic per-file test capsule recorder for `--replay-cache`.

Records executed `(rel_path, qualname)` symbols, touched modules, non-Python
data reads, hermeticity status (rejecting workspace writes outside cache/basetemp),
and exact line/branch coverage slices without adding an extra `sys.monitoring` tool ID.
"""

from __future__ import annotations

import builtins
import hashlib
import io
import os
import stat
import subprocess
import sys
import types
from typing import Any, Callable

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


def _hash_bytes(data: bytes) -> str:
    b3 = _blake3
    if b3 is not None and sys.modules.get("blake3", b3) is not None:
        try:
            return f"blake3:{b3.blake3(data).hexdigest()}"
        except Exception:
            pass
    return f"blake2b:{hashlib.blake2b(data, digest_size=32).hexdigest()}"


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
        self.touched_symbols: set[tuple[str, str]] = set()
        self.touched_modules: set[str] = {test_file}
        self.cap_cov: dict[str, set[int]] = {}
        self.cap_branches: dict[str, set[tuple[int, int]]] = {}
        self.data_reads: dict[str, dict[str, Any]] = {}
        self.hermetic = True
        self._orig_builtin_open: Any = None
        self._orig_io_open: Any = None
        self._orig_os_open: Any = None
        self._orig_popen: Any = None
        self._orig_os_system: Any = None
        self._saved_cov_hits: Any = None
        self._saved_branch_arcs: Any = None
        self._saved_code_hits: Any = None
        self._saved_code_arcs: Any = None
        self._saved_bound_code_ids: Any = None
        self._saved_observer: Any = None

    def _is_inside_writable_temp(self, real: str) -> bool:
        real_cmp = _path_cmp_key(real)
        if self.basetemp_cmp and self.basetemp_pre_cmp:
            if real_cmp == self.basetemp_cmp or real_cmp.startswith(self.basetemp_pre_cmp):
                return True
        rel = real[len(self.root_prefix) :].replace("\\", "/")
        parts = rel.split("/")
        return any(p in (".ryjin_cache", ".pytest_cache", "__pycache__") for p in parts)

    def _inspect_open(self, file_arg: Any, mode: Any) -> None:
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
                self.hermetic = False
            return
        if raw.endswith((".py", ".pyc", ".pyo")):
            return
        if self._is_inside_writable_temp(real):
            return
        rel = real[len(self.root_prefix) :].replace("\\", "/")
        if rel in self.data_reads:
            return
        try:
            st = os.stat(raw)
            if stat.S_ISDIR(st.st_mode):
                return
            if not stat.S_ISREG(st.st_mode):
                self.hermetic = False
                return
            with self._orig_builtin_open(raw, "rb") as f:
                digest = _hash_bytes(f.read())
            self.data_reads[rel] = {
                "rel_path": rel,
                "size": int(st.st_size),
                "mtime_ns": int(st.st_mtime_ns),
                "blake3": digest,
            }
        except OSError:
            self.hermetic = False

    def _on_code_start(self, code: types.CodeType, rel: str) -> None:
        if not rel:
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
            dir_fd = kwargs.get("dir_fd")
            if dir_fd is not None:
                try:
                    raw_p = os.fsdecode(path)
                except Exception:
                    raw_p = ""
                if not raw_p or not os.path.isabs(raw_p):
                    self.hermetic = False
                else:
                    inspect_open(path, "w" if (flags & write_flags) else "r")
            else:
                inspect_open(path, "w" if (flags & write_flags) else "r")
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
                rec_self.hermetic = False
                super().__init__(*args, **kwargs)

        def _wrap_system(cmd: Any) -> int:
            rec_self.hermetic = False
            return orig_system(cmd)

        subprocess.Popen = _HermeticGuardPopen  # type: ignore[misc]
        os.system = _wrap_system  # type: ignore[assignment]

        if self.cov_ctrl is not None:
            self._saved_cov_hits = self.cov_ctrl.cov_hits
            self._saved_branch_arcs = self.cov_ctrl.branch_arcs
            self._saved_code_hits = self.cov_ctrl._code_hit_sets
            self._saved_code_arcs = self.cov_ctrl._code_arc_sets
            self._saved_bound_code_ids = self.cov_ctrl._bound_code_ids
            self._saved_observer = getattr(self.cov_ctrl, "_replay_observer", None)
            if self.enable_cov:
                self.cov_ctrl.cov_hits = self.cap_cov
                self.cov_ctrl.branch_arcs = self.cap_branches
                self.cov_ctrl._code_hit_sets = {}
                self.cov_ctrl._code_arc_sets = {}
                self.cov_ctrl._bound_code_ids = set()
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
            "touched_symbols": sorted([a, b] for (a, b) in self.touched_symbols),
            "touched_modules": sorted(self.touched_modules),
            "data_reads": [self.data_reads[k] for k in sorted(self.data_reads)],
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
