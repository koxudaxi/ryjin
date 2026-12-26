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
import json
import os
import random
import runpy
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
import warnings
from pathlib import Path
from typing import Any

_ORIG_POPEN = subprocess.Popen
_CURRENT_PY_REAL = os.path.realpath(sys.executable)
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
    "PYTHONHASHSEED",
    "PYTHONOPTIMIZE",
    "PYTHONWARNINGS",
    "PYTHONUTF8",
    "PYTHONIOENCODING",
    "PYTHONNOUSERSITE",
    "PYTHONSAFEPATH",
    "PYTHONINSPECT",
    "PYTHONVERBOSE",
    "PYTHONDONTWRITEBYTECODE",
    "PYTHONCASEOK",
    "PYTHONLEGACYWINDOWSSTDIO",
)
_INTERNAL_ENV_KEYS = (
    "RYJIN_SUBPROC_ZYGOTE_ISO",
    "RYJIN_SUBPROC_ZYGOTE_PROJ",
)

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
    for obj in gc.get_objects():
        if isinstance(obj, socket.socket):
            try:
                if obj.fileno() >= 0 and obj.family in (socket.AF_INET, socket.AF_INET6):
                    return True
            except Exception:
                continue
    return False


def _discover_third_party_deps(root: Path) -> list[str]:
    pp = root / "pyproject.toml"
    if not pp.is_file():
        return []
    try:
        data = tomllib.loads(pp.read_text(encoding="utf-8"))
        deps = (data.get("project") or {}).get("dependencies") or []
    except Exception:
        return []
    mods: list[str] = []
    for raw in deps:
        if not isinstance(raw, str):
            continue
        head = raw.split(";", 1)[0].strip()
        for sep in ("[", "<", ">", "=", "!", "~", " "):
            head = head.split(sep, 1)[0].strip()
        norm = head.replace("-", "_")
        if norm and norm.isidentifier() and norm not in _EXCLUDED_MODULE_PREFIXES:
            mods.append(norm)
    seen: set[str] = set()
    out: list[str] = []
    for m in mods:
        if m not in seen:
            seen.add(m)
            out.append(m)
    return out[:16]


def _discover_project_preimports(root: Path) -> list[str]:
    mods = _discover_third_party_deps(root)
    pp = root / "pyproject.toml"
    if pp.is_file():
        try:
            data = tomllib.loads(pp.read_text(encoding="utf-8"))
            scripts = (data.get("project") or {}).get("scripts") or {}
            if isinstance(scripts, dict):
                for target in scripts.values():
                    if isinstance(target, str):
                        mod = target.split(":", 1)[0].strip()
                        if mod and mod.split(".", 1)[0] not in _EXCLUDED_MODULE_PREFIXES:
                            mods.append(mod)
        except Exception:
            pass
    for pkg_base in (root / "src", root):
        if not pkg_base.is_dir():
            continue
        try:
            for entry in os.scandir(pkg_base):
                if not entry.is_dir():
                    continue
                name = entry.name
                if name.startswith(".") or name in ("tests", "test", "scripts", "docs", "build", "dist"):
                    continue
                if name in _EXCLUDED_MODULE_PREFIXES:
                    continue
                if (Path(entry.path) / "__init__.py").is_file():
                    mods.append(name)
        except OSError:
            pass
    seen: set[str] = set()
    out: list[str] = []
    for m in mods:
        if m not in seen:
            seen.add(m)
            out.append(m)
    return out[:12]


def _install_grandchild_coverage(req: dict[str, Any]) -> Any:
    spool_dir = str(req.get("cov_spool_dir") or "")
    src_root = str(req.get("cov_src_root") or "")
    subproc_cov = bool(req.get("subproc_cov", False))
    subproc_branch = bool(req.get("subproc_branch", False))
    cov_paths_raw = str(req.get("cov_paths_json") or "")
    force_settrace = bool(req.get("force_settrace", False))
    active_test = str(req.get("active_test_file") or "")
    if not spool_dir or not src_root:
        return lambda: None

    import marshal
    import re as _re

    root_real = os.path.realpath(src_root)
    root_posix = root_real.replace("\\", "/").rstrip("/")
    prefix = root_real if root_real.endswith(os.sep) else root_real + os.sep
    excl_parts = {".venv", "venv", "site-packages", "_pytest", "pluggy"}
    cov_path_rules: list[tuple[str, list[Any]]] = []
    if cov_paths_raw:
        try:
            for grp in json.loads(cov_paths_raw):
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

    lines: dict[str, set[int]] = {}
    branches: dict[str, set[tuple[int, int]]] = {}
    reached: set[str] = set()
    rel_cache: dict[str, str] = {}
    off_cache: dict[int, dict[int, int]] = {}
    trail_cache: dict[int, dict[int, tuple[int, int | None, int | None]]] = {}
    code_refs: list[Any] = []
    self_file = os.path.realpath(__file__)

    import dis as _dis

    _for_ops = frozenset(_dis.opmap[n] for n in ("FOR_ITER", "SEND") if n in _dis.opmap)
    _jmp_ops = frozenset(
        _dis.opmap[n]
        for n in ("JUMP_FORWARD", "JUMP_BACKWARD", "JUMP_BACKWARD_NO_INTERRUPT")
        if n in _dis.opmap
    )
    _plumb_ops = frozenset(
        _dis.opmap[n]
        for n in ("NOP", "NOT_TAKEN", "END_FOR", "POP_ITER", "END_ASYNC_FOR")
        if n in _dis.opmap
    )
    _ret_ops = frozenset(
        _dis.opmap[n]
        for n in ("RETURN_VALUE", "RETURN_CONST", "RETURN_GENERATOR")
        if n in _dis.opmap
    )
    _j_ops = frozenset(_dis.hasjrel) | frozenset(_dis.hasjabs)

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
        code_refs.append(co)
        return im

    def _resolve_arc(co: Any, src_off: int, dst_off: int) -> tuple[int, int] | None:
        omap = _o2l(co)
        fl = omap.get(src_off)
        tl = omap.get(dst_off)
        if fl is None or tl is None:
            return None
        im = _inst_map(co)
        src_info = im.get(src_off)
        dst_info = im.get(dst_off)
        if dst_info is None:
            return (fl, tl)
        walk = False
        if tl == fl:
            if (
                (src_info is not None and (src_info[0] in _for_ops or src_info[1] == dst_off))
                or dst_info[0] in _jmp_ops
                or dst_info[0] in _plumb_ops
            ):
                walk = True
        elif dst_info[0] in _jmp_ops:
            walk = True
        if walk:
            cur: int | None = dst_off
            seen: set[int] = set()
            while cur is not None and cur not in seen:
                seen.add(cur)
                info = im.get(cur)
                if info is None:
                    break
                l2 = omap.get(cur)
                if l2 is not None and l2 != fl:
                    tl = l2
                    break
                op, jt, nxt = info
                if op in _jmp_ops and jt is not None:
                    cur = jt
                    continue
                if op in _ret_ops:
                    tl = -(co.co_firstlineno or 1)
                    break
                if jt is not None:
                    break
                cur = nxt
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
                if cand and os.path.isfile(os.path.join(root_real, *cand.split("/"))):
                    return cand
        return ""

    def _to_rel(fn: str) -> str:
        cached = rel_cache.get(fn)
        if cached is not None:
            return cached
        if not fn or fn.startswith("<"):
            rel_cache[fn] = ""
            return ""
        real = os.path.realpath(fn)
        if real == self_file:
            rel_cache[fn] = ""
            return ""
        if real.startswith(prefix):
            rel = real[len(prefix) :].replace("\\", "/")
            parts = rel.split("/")
            if parts[-1] == "zygote_host.py" or any(p in excl_parts for p in parts):
                rel = _remap(real)
        else:
            rel = _remap(real)
        rel_cache[fn] = rel
        return rel

    def _o2l(co: Any) -> dict[int, int]:
        cid = id(co)
        m = off_cache.get(cid)
        if m is not None:
            return m
        m = {}
        for s, e, ln in co.co_lines():
            if ln is not None:
                for o in range(s, e, 2):
                    m[o] = ln
        off_cache[cid] = m
        code_refs.append(co)
        return m

    mon = None if force_settrace else getattr(sys, "monitoring", None)
    tool_id = getattr(mon, "COVERAGE_ID", 1) if mon is not None else 1
    mon_ok = False
    used_settrace = False
    if mon is not None:
        try:
            disable = mon.DISABLE
            mon.restart_events()
            mon.use_tool_id(tool_id, "ryjin_subproc_cov")
            if subproc_cov:
                def _on_line(code: Any, lineno: int) -> Any:
                    rel = _to_rel(code.co_filename)
                    if rel:
                        reached.add(rel)
                        lines.setdefault(rel, set()).add(lineno)
                    return disable

                mon.register_callback(tool_id, mon.events.LINE, _on_line)
                mask = mon.events.LINE
                if subproc_branch:
                    has_split = hasattr(mon.events, "BRANCH_LEFT") and hasattr(mon.events, "BRANCH_RIGHT")

                    def _on_br(code: Any, src_off: int, dst_off: int) -> Any:
                        rel = _to_rel(code.co_filename)
                        if rel:
                            arc = _resolve_arc(code, src_off, dst_off)
                            if arc is not None:
                                branches.setdefault(rel, set()).add(arc)
                        return disable if has_split else None

                    if has_split:
                        mon.register_callback(tool_id, mon.events.BRANCH_LEFT, _on_br)
                        mon.register_callback(tool_id, mon.events.BRANCH_RIGHT, _on_br)
                        mask |= mon.events.BRANCH_LEFT | mon.events.BRANCH_RIGHT
                    elif hasattr(mon.events, "BRANCH"):
                        mon.register_callback(tool_id, mon.events.BRANCH, _on_br)
                        mask |= mon.events.BRANCH
                mon.set_events(tool_id, mask)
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
    if not mon_ok:
        def _st_trace(frame: Any, event: str, _arg: Any) -> Any:
            if event != "call":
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

    def _flush() -> None:
        if used_settrace:
            sys.settrace(None)
        if lines or reached or branches:
            try:
                payload = marshal.dumps({
                    "test_file": active_test,
                    "lines": {k: tuple(sorted(v)) for k, v in lines.items()},
                    "branches": {k: tuple(sorted(v)) for k, v in branches.items()},
                    "reached": tuple(sorted(reached)),
                })
                base = os.path.join(spool_dir, f"spool_{os.getpid()}_{time.time_ns()}.marshal")
                tmp = base + ".tmp"
                with open(tmp, "wb") as f:
                    f.write(payload)
                os.replace(tmp, base)
            except Exception:
                pass
        if mon_ok and mon is not None:
            try:
                mon.set_events(tool_id, 0)
                mon.free_tool_id(tool_id)
            except Exception:
                pass

    return _flush


def _run_grandchild(req: dict[str, Any], fds: list[int], close_extra: list[int], isolated: bool) -> None:
    exit_code = 0
    flush_cov = lambda: None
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

        for sig in (signal.SIGPIPE, signal.SIGINT, signal.SIGTERM, signal.SIGHUP, signal.SIGQUIT):
            try:
                signal.signal(sig, signal.SIG_DFL if sig != signal.SIGPIPE else signal.SIG_DFL)
            except (OSError, ValueError):
                pass
        try:
            signal.set_wakeup_fd(-1)
        except (OSError, ValueError):
            pass

        random.seed()
        warnings.resetwarnings()

        env = req.get("env")
        if isinstance(env, dict):
            os.environ.clear()
            for k, v in env.items():
                if k not in _INTERNAL_ENV_KEYS:
                    os.environ[str(k)] = str(v)
        cwd = req.get("cwd")
        if cwd:
            os.chdir(str(cwd))
        if not isolated:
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

        # Rebind stdio to fresh binary/text wrappers matching the dup2'd descriptors.
        unbuf = bool(req.get("unbuffered", False))
        sys.stdin = open(0, "r", closefd=False, encoding="utf-8", errors="surrogateescape")
        sys.stdout = open(
            1,
            "w",
            buffering=(1 if unbuf else -1),
            closefd=False,
            encoding="utf-8",
            errors="surrogateescape",
        )
        sys.stderr = open(
            2,
            "w",
            buffering=1,
            closefd=False,
            encoding="utf-8",
            errors="surrogateescape",
        )

        flush_cov = _install_grandchild_coverage(req)

        mode = str(req["mode"])
        target = str(req["target"])
        extra_args = [str(a) for a in (req.get("args") or ())]
        if mode == "c":
            sys.argv = ["-c", *extra_args]
            if not isolated:
                cwd_str = os.getcwd()
                if cwd_str not in sys.path:
                    sys.path.insert(0, cwd_str)
            ns: dict[str, Any] = {"__name__": "__main__", "__package__": None}
            exec(compile(target, "<string>", "exec"), ns)
        elif mode == "m":
            sys.argv = [target, *extra_args]
            if not isolated:
                cwd_str = os.getcwd()
                if cwd_str not in sys.path:
                    sys.path.insert(0, cwd_str)
            runpy.run_module(target, run_name="__main__", alter_sys=True)
        else:
            script_abs = os.path.abspath(target)
            sys.argv = [target, *extra_args]
            if not isolated:
                sdir = os.path.dirname(script_abs)
                if sdir and sdir not in sys.path:
                    sys.path.insert(0, sdir)
            runpy.run_path(script_abs, run_name="__main__")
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
    except BaseException:
        try:
            traceback.print_exc(file=sys.stderr)
            sys.stderr.flush()
        except Exception:
            pass
        exit_code = 1
    finally:
        try:
            atexit._run_exitfuncs()
        except Exception:
            pass
        try:
            flush_cov()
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
        os._exit(exit_code & 0xFF)


def _server_main(layer: str, sock_path: str, lifeline_fd: int, root_dir: str) -> int:
    isolated = layer == "isolated"
    deps_only = layer == "deps"
    if isolated:
        if threading.active_count() != 1:
            return 2
        if any(m in sys.modules for m in _FORBIDDEN_ISO_MODULES):
            return 3
    elif deps_only:
        root_real = os.path.realpath(root_dir)
        root_pre = root_real if root_real.endswith(os.sep) else root_real + os.sep
        for mod_name in _discover_third_party_deps(Path(root_dir)):
            try:
                before = set(sys.modules.keys())
                importlib.import_module(mod_name)
                for added in list(set(sys.modules.keys()) - before):
                    mobj = sys.modules.get(added)
                    mfile = getattr(mobj, "__file__", None)
                    if isinstance(mfile, str) and mfile:
                        mreal = os.path.realpath(mfile)
                        if mreal == root_real or mreal.startswith(root_pre):
                            sys.modules.pop(added, None)
            except Exception:
                pass
        if threading.active_count() != 1 or _has_open_inet_sockets():
            return 4
        gc.collect()
        if hasattr(gc, "freeze"):
            gc.freeze()
    else:
        root = Path(root_dir)
        for p_cand in (root / "src", root):
            if p_cand.is_dir():
                ps = str(p_cand)
                if ps not in sys.path:
                    sys.path.insert(0, ps)
        for mod_name in _discover_project_preimports(root):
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
        if threading.active_count() != 1 or _has_open_inet_sockets():
            return 4
        gc.collect()
        if hasattr(gc, "freeze"):
            gc.freeze()

    wake_r, wake_w = os.pipe()
    os.set_blocking(wake_r, False)
    os.set_blocking(wake_w, False)
    signal.signal(signal.SIGCHLD, lambda *_: None)
    signal.set_wakeup_fd(wake_w)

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
        try:
            os.unlink(self.sock_path)
        except OSError:
            pass


class SubprocZygoteManager:
    def __init__(self, root: Path, enabled: bool = True) -> None:
        self.root = root
        self.enabled = bool(enabled and _IS_POSIX_SUPPORTED)
        self._dir: str | None = None
        self._layers: dict[str, _ForkServerProc] = {}
        self._ctrl_sock_path: str | None = None
        self._ctrl_srv: socket.socket | None = None
        self._ctrl_stop = threading.Event()
        self._ctrl_thread: threading.Thread | None = None
        self._lock = threading.Lock()
        self._base_env_sensitive = {k: os.environ.get(k) for k in _ENV_INTERPRETER_SENSITIVE}

    def _ensure_dir(self) -> str:
        if self._dir is None or not os.path.isdir(self._dir):
            self._dir = tempfile.mkdtemp(prefix="ryjin_sz_")
            os.chmod(self._dir, 0o700)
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
        sock_path = os.path.join(d, f"ctrl_{os.getpid()}.sock")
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

    def _spawn_layer(self, layer: str) -> _ForkServerProc | None:
        if not self.enabled:
            return None
        d = self._ensure_dir()
        sock_path = os.path.join(d, f"{layer}_{time.time_ns()}.sock")
        life_r, life_w = os.pipe()
        os.set_inheritable(life_r, True)
        cmd = [sys.executable]
        if layer == "isolated":
            cmd.append("-I")
        cmd.extend([os.path.realpath(__file__), "--server", layer, sock_path, str(life_r), str(self.root)])
        env = {k: v for k, v in os.environ.items() if k not in _INTERNAL_ENV_KEYS}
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

    def _ensure_layer_locked(self, layer: str) -> str | None:
        if layer not in ("isolated", "project", "deps"):
            return None
        proc = self._layers.get(layer)
        if proc is None or not proc.alive():
            if proc is not None:
                proc.stop()
            proc = self._spawn_layer(layer)
            if proc is None:
                self._layers.pop(layer, None)
                return None
            self._layers[layer] = proc
        return proc.sock_path

    def prepare_config(self) -> dict[str, Any]:
        with self._lock:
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
                            with self._lock:
                                sock_p = self._ensure_layer_locked(layer)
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
            for layer in ("project", "deps"):
                proc = self._layers.pop(layer, None)
                if proc is not None:
                    proc.stop()
        return self.prepare_config()

    def close(self) -> None:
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


def _request_layer_sock(ctrl_sock: str, layer: str) -> str | None:
    try:
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as cli:
            cli.settimeout(6.0)
            cli.connect(ctrl_sock)
            _send_frame_fds(cli, {"ensure": layer})
            reply, _ = _recv_frame_fds(cli)
            sock_p = reply.get("sock")
            if isinstance(sock_p, str) and os.path.exists(sock_p):
                return sock_p
    except Exception:
        return None
    return None


def _parse_python_command(args: Any) -> tuple[bool, bool, str, str, list[str]] | None:
    if not isinstance(args, (list, tuple)) or len(args) < 2:
        return None
    exe = args[0]
    if not isinstance(exe, (str, os.PathLike)):
        return None
    try:
        if os.path.realpath(os.fspath(exe)) != _CURRENT_PY_REAL:
            return None
    except OSError:
        return None
    tokens = [os.fspath(a) if isinstance(a, os.PathLike) else a for a in args[1:]]
    if not all(isinstance(t, str) for t in tokens):
        return None

    isolated = False
    unbuffered = False
    idx = 0
    while idx < len(tokens):
        tok = tokens[idx]
        if tok == "-I":
            isolated = True
            idx += 1
        elif tok == "-u":
            unbuffered = True
            idx += 1
        elif tok == "-B":
            idx += 1
        elif tok == "-c":
            if idx + 1 >= len(tokens):
                return None
            return (isolated, unbuffered, "c", tokens[idx + 1], tokens[idx + 2 :])
        elif tok == "-m":
            if idx + 1 >= len(tokens):
                return None
            mod = tokens[idx + 1]
            if mod in _BYPASS_MODULE_NAMES:
                return None
            return (isolated, unbuffered, "m", mod, tokens[idx + 2 :])
        elif tok.startswith("-"):
            return None
        else:
            if not os.path.isfile(tok):
                return None
            return (isolated, unbuffered, "script", tok, tokens[idx + 1 :])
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
        ) else _parse_python_command(args)

        use_sock: str | None = None
        if parsed is not None:
            isolated, unbuffered, mode, target, extra_args = parsed
            eff_env = dict(os.environ if env is None else env)
            if not all(isinstance(k, str) and isinstance(v, str) for k, v in eff_env.items()):
                parsed = None
            else:
                sens = cfg.get("env_sensitive") or {}
                if any(eff_env.get(k) != sens.get(k) for k in _ENV_INTERPRETER_SENSITIVE):
                    parsed = None
                elif not isolated:
                    # Bypass project fork server when PYTHONPATH introduces external override paths.
                    pp = eff_env.get("PYTHONPATH", "")
                    if pp:
                        eff_cwd = os.fspath(cwd) if cwd is not None else os.getcwd()
                        root_r = os.path.realpath(str(cfg.get("root") or ""))
                        boot_dir = os.path.realpath(eff_env.get("RYJIN_COV_BOOT_DIR", "")) if eff_env.get("RYJIN_COV_BOOT_DIR") else ""
                        for part in pp.split(os.pathsep):
                            if not part:
                                continue
                            cand = part if os.path.isabs(part) else os.path.join(eff_cwd, part)
                            pr = os.path.realpath(cand)
                            if pr != boot_dir and pr != root_r and pr != os.path.join(root_r, "src"):
                                parsed = None
                                break
                if parsed is not None:
                    ctrl_sock = cfg.get("ctrl_sock")
                    if not isinstance(ctrl_sock, str) or not os.path.exists(ctrl_sock):
                        parsed = None
                    else:
                        subproc_cov_active = eff_env.get("RYJIN_SUBPROC_COV", "0") == "1"
                        layer = "isolated" if isolated else ("deps" if subproc_cov_active else "project")
                        use_sock = _request_layer_sock(ctrl_sock, layer)
                        if not use_sock:
                            parsed = None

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

        isolated, unbuffered, mode, target, extra_args = parsed
        eff_env = {k: v for k, v in (os.environ if env is None else env).items() if k not in _INTERNAL_ENV_KEYS}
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
                "cwd": os.fspath(cwd) if cwd is not None else os.getcwd(),
                "env": eff_env,
                "unbuffered": unbuffered,
                "cov_spool_dir": os.environ.get("RYJIN_COV_SPOOL_DIR", ""),
                "cov_src_root": os.environ.get("RYJIN_COV_SRC_ROOT", ""),
                "subproc_cov": os.environ.get("RYJIN_SUBPROC_COV", "0") == "1",
                "subproc_branch": os.environ.get("RYJIN_SUBPROC_COV_BRANCH", "0") == "1",
                "cov_paths_json": os.environ.get("RYJIN_COV_PATHS_JSON", ""),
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
        sel = selectors.DefaultSelector()
        try:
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
    sys.exit(_server_main(sys.argv[2], sys.argv[3], int(sys.argv[4]), sys.argv[5]))
