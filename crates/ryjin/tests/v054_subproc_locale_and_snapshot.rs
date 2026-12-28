//! Regression tests for fork-server AST hazard filtering, locale compatibility,
//! grandchild coverage bytecode stepping, and inline snapshot fast-path semantics.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempRepo {
    path: PathBuf,
    python: String,
}

impl TempRepo {
    fn new(prefix: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "ryjin_v054_subproc_snap_{prefix}_{}_{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        let python = std::env::var("RYJIN_TEST_PYTHON")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                let dcg_py = Path::new("/tmp/dcg-ryjin-test/.venv/bin/python");
                if dcg_py.exists() {
                    dcg_py.to_string_lossy().to_string()
                } else {
                    let bench_py = Path::new("/Users/koudai/dcg-remote/bench/.venv/bin/python");
                    if bench_py.exists() {
                        bench_py.to_string_lossy().to_string()
                    } else if Command::new("python3")
                        .args(["-c", "import pytest"])
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status()
                        .map(|s| s.success())
                        .unwrap_or(false)
                    {
                        "python3".to_string()
                    } else {
                        "python".to_string()
                    }
                }
            });
        Self { path, python }
    }

    fn write(&self, rel: &str, contents: &str) {
        let full = self.path.join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(full, contents).unwrap();
    }

    fn run(&self, args: &[&str]) -> std::process::Output {
        Command::new(env!("CARGO_BIN_EXE_ryjin"))
            .arg("--root")
            .arg(&self.path)
            .args(args)
            .current_dir(&self.path)
            .env_remove("PYTEST_ADDOPTS")
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[cfg(unix)]
#[test]
fn subproc_ast_hazards_ignore_comments_strings_and_hash_store() {
    let repo = TempRepo::new("ast_hazards");
    let py_src = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../python")
        .canonicalize()
        .unwrap();
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    );
    repo.write(
        "tests/test_hazards.py",
        &format!(
            r##"
import subprocess
import sys
from pathlib import Path

sys.path.insert(0, {py_src:?})
from ryjin import _subproc_zygote as sz

def test_sys_modules_and_hash_ast_filters(tmp_path: Path) -> None:
    assert sz._code_inspects_sys_modules("# mentions sys.modules in comment\nx = 1\n") is False
    assert sz._code_inspects_sys_modules('"""doc about sys.modules"""\nx = 1\n') is False
    assert sz._code_inspects_sys_modules('label = "sys.modules"\nprint(label)\n') is False

    assert sz._code_inspects_sys_modules("import sys\nprint('os' in sys.modules)\n") is True
    assert sz._code_inspects_sys_modules("import sys as s\nprint(len(s.modules))\n") is True
    assert sz._code_inspects_sys_modules("from sys import modules\nprint(len(modules))\n") is True
    assert sz._code_inspects_sys_modules("import sys\nprint(getattr(sys, 'modules'))\n") is True
    assert (
        sz._code_inspects_sys_modules('exec("import sys; print(\'socket\' in sys.modules)")\n')
        is True
    )

    assert sz._code_needs_direct_spawn("hash = 123\n", need_fresh_hash_seed=True) is False
    assert sz._code_needs_direct_spawn("hash: int = 123\n", need_fresh_hash_seed=True) is False
    assert sz._code_needs_direct_spawn("print(hash('a'))\n", need_fresh_hash_seed=True) is True
    assert sz._code_needs_direct_spawn("fn = hash\n", need_fresh_hash_seed=True) is True
    assert sz._code_needs_direct_spawn(
        "import builtins\nprint(builtins.hash('a'))\n",
        need_fresh_hash_seed=True,
    ) is True

    root = tmp_path / "proj"
    root.mkdir()
    (root / "pyproject.toml").write_text(
        '[project]\nname = "demo"\nversion = "0.1.0"\n',
        encoding="utf-8",
    )
    mgr = sz.SubprocZygoteManager(root, enabled=True)
    try:
        cfg = mgr.prepare_config(subproc_cov=False)
        mgr.start_control_loop()
        sz.install_popen_hook(cfg)
        proc = subprocess.Popen(
            [sys.executable, "-c", "# sys.modules\nhash = 123\nprint('ok', 'sys.modules')"],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        out, err = proc.communicate(timeout=10)
        assert proc.returncode == 0, err
        assert out.strip() == "ok sys.modules"
        assert getattr(proc, "_zygote_mode", False) is True
    finally:
        sz.install_popen_hook(None)
        mgr.close()
"##
        ),
    );

    let out = repo.run(&[
        "--cold",
        "--no-subproc-zygote",
        "--python",
        &repo.python,
        "tests/test_hazards.py",
    ]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[cfg(unix)]
#[test]
fn subproc_locale_env_compatibility() {
    let repo = TempRepo::new("locale_compat");
    let py_src = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../python")
        .canonicalize()
        .unwrap();
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    );
    repo.write(
        "tests/test_locale.py",
        &format!(
            r#"
import os
import subprocess
import sys
from pathlib import Path

sys.path.insert(0, {py_src:?})
from ryjin import _subproc_zygote as sz

def test_locale_env_compatible_unit_and_dispatch(tmp_path: Path) -> None:
    for key in ("LC_ALL", "LC_CTYPE", "LANG"):
        assert key not in sz._ENV_INTERPRETER_SENSITIVE

    utf8_sens = {{
        "LC_ALL": None,
        "LC_CTYPE": None,
        "LANG": "en_US.UTF-8",
        "PYTHONCOERCECLOCALE": None,
    }}
    assert sz._locale_env_compatible({{"PATH": "/usr/bin"}}, utf8_sens) is True
    assert sz._locale_env_compatible({{"PATH": "/usr/bin", "LANG": "en_US.UTF-8"}}, utf8_sens) is True
    assert sz._locale_env_compatible({{"PATH": "/usr/bin", "LANG": "C.UTF-8"}}, utf8_sens) is True
    assert sz._locale_env_compatible({{"PATH": "/usr/bin", "LC_ALL": "en_GB.utf8"}}, utf8_sens) is True

    assert sz._locale_env_compatible({{"PATH": "/usr/bin", "LANG": "C"}}, utf8_sens) is False
    assert sz._locale_env_compatible({{"PATH": "/usr/bin", "LC_ALL": "POSIX"}}, utf8_sens) is False
    assert sz._locale_env_compatible(
        {{"PATH": "/usr/bin", "LC_CTYPE": "ISO8859-1", "LANG": "en_US.UTF-8"}},
        utf8_sens,
    ) is False
    assert sz._locale_env_compatible(
        {{"PATH": "/usr/bin", "LANG": "en_US.UTF-8", "PYTHONCOERCECLOCALE": "0"}},
        utf8_sens,
    ) is False

    coerce_off_sens = dict(utf8_sens, PYTHONCOERCECLOCALE="0")
    assert sz._locale_env_compatible({{"PATH": "/usr/bin"}}, coerce_off_sens) is False
    assert sz._locale_env_compatible(
        {{"LANG": "en_US.UTF-8", "PYTHONCOERCECLOCALE": "0"}},
        coerce_off_sens,
    ) is True

    root = tmp_path / "proj"
    root.mkdir()
    (root / "pyproject.toml").write_text(
        '[project]\nname = "demo"\nversion = "0.1.0"\n',
        encoding="utf-8",
    )
    mgr = sz.SubprocZygoteManager(root, enabled=True)
    try:
        for key in ("LC_ALL", "LC_CTYPE", "LANG", "PYTHONCOERCECLOCALE"):
            assert key in mgr._base_env_sensitive
        cfg = mgr.prepare_config(subproc_cov=False)
        mgr.start_control_loop()
        sz.install_popen_hook(cfg)

        minimal_env = {{"PATH": os.environ.get("PATH", "")}}
        p_min = subprocess.Popen(
            [sys.executable, "-c", "print('min-ok')"],
            env=minimal_env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        out_min, err_min = p_min.communicate(timeout=10)
        assert p_min.returncode == 0, err_min
        assert out_min.strip() == "min-ok"
        assert getattr(p_min, "_zygote_mode", False) is True

        c_env = {{"PATH": os.environ.get("PATH", ""), "LC_ALL": "C", "PYTHONCOERCECLOCALE": "0"}}
        p_c = subprocess.Popen(
            [sys.executable, "-c", "print('c-ok')"],
            env=c_env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        out_c, err_c = p_c.communicate(timeout=10)
        assert p_c.returncode == 0, err_c
        assert out_c.strip() == "c-ok"
        assert getattr(p_c, "_zygote_mode", False) is False
    finally:
        sz.install_popen_hook(None)
        mgr.close()
"#
        ),
    );

    let out = repo.run(&[
        "--cold",
        "--no-subproc-zygote",
        "--python",
        &repo.python,
        "tests/test_locale.py",
    ]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[cfg(unix)]
#[test]
fn grandchild_coverage_3000_functions_and_exiting_flush() {
    let repo = TempRepo::new("grandchild_cov_3k");
    let py_src = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../python")
        .canonicalize()
        .unwrap();
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    );
    repo.write(
        "tests/test_cov_3k.py",
        &format!(
            r#"
import marshal
import os
import sys
from pathlib import Path

sys.path.insert(0, {py_src:?})
from ryjin import _subproc_zygote as sz

def _write_big_mod(path: Path, count: int) -> None:
    chunks = []
    for i in range(count):
        chunks.append(f"def fn_{{i}}(x):\n    if x > 0:\n        y = x + {{i}}\n")
    chunks.append("def run_all():\n")
    for i in range(count):
        chunks.append(f"    fn_{{i}}(1)\n    fn_{{i}}(0)\n")
    path.write_text("".join(chunks), encoding="utf-8")

def test_3000_function_branch_coverage_and_exiting_flush(tmp_path: Path) -> None:
    src_root = tmp_path / "src_proj"
    spool_exiting = tmp_path / "spool_exiting"
    spool_normal = tmp_path / "spool_normal"
    src_root.mkdir()
    spool_exiting.mkdir()
    spool_normal.mkdir()
    mod_path = src_root / "big_mod.py"
    _write_big_mod(mod_path, 3000)
    src_text = mod_path.read_text(encoding="utf-8")

    # Run exiting=True flush in-process and observe set_local_events(..., 0) count.
    mon = getattr(sys, "monitoring", None)
    if hasattr(sys, "_ryjin_subproc_cov_pid"):
        delattr(sys, "_ryjin_subproc_cov_pid")
    flush_cov = sz._install_grandchild_coverage({{
        "cov_spool_dir": str(spool_exiting),
        "cov_src_root": str(src_root),
        "subproc_cov": True,
        "subproc_branch": True,
    }})
    ns = {{}}
    exec(compile(src_text, str(mod_path), "exec"), ns)
    ns["run_all"]()

    cleared_on_exit = []
    if mon is not None:
        orig_set_local = mon.set_local_events
        def _spy(tool_id, code, events):
            if events == 0:
                cleared_on_exit.append(code)
            return orig_set_local(tool_id, code, events)
        mon.set_local_events = _spy
        try:
            flush_cov(True)
        finally:
            mon.set_local_events = orig_set_local
    else:
        flush_cov(True)

    assert cleared_on_exit == []
    spools = [p for p in spool_exiting.iterdir() if p.suffix == ".marshal"]
    assert len(spools) == 1
    data = marshal.loads(spools[0].read_bytes())
    assert "big_mod.py" in data["lines"]
    assert "big_mod.py" in data["branches"]
    branches = set(data["branches"]["big_mod.py"])
    # Each fn_i spans 3 lines (def at 3*i+1, if at 3*i+2, body at 3*i+3).
    # Taking both branches produces (if_line, body_line), (if_line, -def_line), and (body_line, -def_line).
    assert len(data["lines"]["big_mod.py"]) >= 15000
    assert (2, 3) in branches
    assert (2, -1) in branches
    assert (3, -1) in branches
    assert (8999, 9000) in branches
    assert (8999, -8998) in branches
    assert (9000, -8998) in branches
    assert len(branches) >= 9000

    # Verify non-exiting flush still clears local events cleanly.
    if mon is not None:
        if hasattr(sys, "_ryjin_subproc_cov_pid"):
            delattr(sys, "_ryjin_subproc_cov_pid")
        flush_norm = sz._install_grandchild_coverage({{
            "cov_spool_dir": str(spool_normal),
            "cov_src_root": str(src_root),
            "subproc_cov": True,
            "subproc_branch": True,
        }})
        small_src = "def tiny(x):\n    if x:\n        return 1\n    return 0\ntiny(1)\ntiny(0)\n"
        small_path = src_root / "small_mod.py"
        small_path.write_text(small_src, encoding="utf-8")
        exec(compile(small_src, str(small_path), "exec"), {{}})

        cleared_on_normal = []
        orig_set_local = mon.set_local_events
        def _spy_norm(tool_id, code, events):
            if events == 0:
                cleared_on_normal.append(code)
            return orig_set_local(tool_id, code, events)
        mon.set_local_events = _spy_norm
        try:
            flush_norm(False)
        finally:
            mon.set_local_events = orig_set_local
        assert len(cleared_on_normal) >= 2
"#
        ),
    );

    let out = repo.run(&[
        "--cold",
        "--no-subproc-zygote",
        "--python",
        &repo.python,
        "tests/test_cov_3k.py",
    ]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn snapshot_fast_path_and_dynamic_update_mode() {
    let repo = TempRepo::new("snapshot_fast");
    let py_src = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../python")
        .canonicalize()
        .unwrap();
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    );
    repo.write(
        "tests/test_snapshot_semantics.py",
        &format!(
            r#"
import importlib
import os
import sys
import pytest

sys.path.insert(0, {py_src:?})
snap = importlib.import_module("ryjin.snapshot")
snapshot = snap.snapshot

def test_snapshot_non_update_and_dynamic_env() -> None:
    prev_env = os.environ.pop("RYJIN_SNAPSHOT_UPDATE", None)
    snap._reset_update_mode(False)
    try:
        uninit = snapshot()
        assert uninit is snap._UNINITIALIZED
        assert repr(uninit) == "snapshot()"
        with pytest.raises(AssertionError, match="Uninitialized ryjin.snapshot"):
            _ = 1 == uninit
        with pytest.raises(AssertionError, match="Uninitialized ryjin.snapshot"):
            _ = 1 != uninit

        payload = {{"a": [1, 2], "b": None}}
        assert snapshot(payload) is payload
        assert snapshot(None) is None
        assert snapshot(0) == 0

        with pytest.raises(TypeError, match="takes at most 1 positional argument \\(2 given\\)"):
            snapshot(1, 2)
        with pytest.raises(TypeError, match="takes at most 1 positional argument \\(3 given\\)"):
            snapshot(1, 2, 3)

        # Dynamic env var toggle must bypass the non-update fast path immediately.
        os.environ["RYJIN_SNAPSHOT_UPDATE"] = "1"
        assert snap._is_update_mode() is True
        cap = snapshot(10)
        assert isinstance(cap, snap._SnapshotCapture)
        assert (20 == cap) is True
        recs = snap._drain_records()
        assert len(recs) == 1
        assert recs[0]["formatted"] == "20"
        assert recs[0]["needs_write"] is True

        del os.environ["RYJIN_SNAPSHOT_UPDATE"]
        assert snap._is_update_mode() is False
        assert snapshot(99) == 99

        # Explicit _reset_update_mode toggle and record reset.
        snap._reset_update_mode(True)
        assert snap._is_update_mode() is True
        assert ("hello" == snapshot()) is True
        recs2 = snap._drain_records()
        assert len(recs2) == 1
        assert recs2[0]["formatted"] == "'hello'"
        assert recs2[0]["needs_write"] is True

        assert ("pending" == snapshot()) is True
        snap._reset_update_mode(False)
        assert snap._is_update_mode() is False
        assert snap._drain_records() == []
    finally:
        snap._reset_update_mode(False)
        if prev_env is None:
            os.environ.pop("RYJIN_SNAPSHOT_UPDATE", None)
        else:
            os.environ["RYJIN_SNAPSHOT_UPDATE"] = prev_env
"#
        ),
    );

    let out = repo.run(&[
        "--cold",
        "--no-subproc-zygote",
        "--python",
        &repo.python,
        "tests/test_snapshot_semantics.py",
    ]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}
