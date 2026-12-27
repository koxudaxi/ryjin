//! Regression tests for fork-server `__mp_main__`/entrypoint probing,
//! balanced `sys.modules` hazard locking, and subprocess coverage caching.

use serde_json::Value;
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
            "ryjin_v050_dcg_reg_{prefix}_{}_{id}",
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
fn fork_server_syncs_mp_main_and_original_dir_for_spawn_executor() {
    let repo = TempRepo::new("mp_main_spawn");
    let py_src = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../python")
        .canonicalize()
        .unwrap();
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    );
    repo.write(
        "tests/test_mp_pool.py",
        &format!(
            r#"
import subprocess
import sys
from pathlib import Path

sys.path.insert(0, {py_src:?})
from ryjin import _subproc_zygote as sz

def test_spawn_pool_in_subdir(tmp_path: Path) -> None:
    root = tmp_path / "proj"
    root.mkdir()
    (root / "pyproject.toml").write_text(
        '[project]\nname = "demo"\nversion = "0.1.0"\ndependencies = ["fake_mp_dep"]\n',
        encoding="utf-8",
    )
    work = tmp_path / "repo"
    (work / "scripts").mkdir(parents=True)
    script = work / "scripts" / "pool_job.py"
    script.write_text(
        "import multiprocessing, os\n"
        "from concurrent.futures import ProcessPoolExecutor\n"
        "from dataclasses import dataclass\n"
        "@dataclass\n"
        "class Tally:\n"
        "    count: int = 0\n"
        "def run_one(n: int) -> Tally:\n"
        "    return Tally(count=n)\n"
        "if __name__ == '__main__':\n"
        "    import multiprocessing.process as mpp\n"
        "    assert mpp.ORIGINAL_DIR == os.path.abspath(os.getcwd())\n"
        "    with ProcessPoolExecutor(2, mp_context=multiprocessing.get_context('spawn')) as pool:\n"
        "        res = [f.result() for f in (pool.submit(run_one, 1), pool.submit(run_one, 2))]\n"
        "    print([r.count for r in res])\n",
        encoding="utf-8",
    )

    mgr = sz.SubprocZygoteManager(root, enabled=True, prewarm_cexts=["multiprocessing"])
    try:
        cfg = mgr.prepare_config(prewarm_cexts=["multiprocessing"], subproc_cov=False)
        mgr.start_control_loop()
        sz.install_popen_hook(cfg)
        proc = subprocess.run(
            [sys.executable, "scripts/pool_job.py"],
            cwd=work,
            capture_output=True,
            text=True,
            check=False,
        )
        assert proc.returncode == 0, f"stdout={{proc.stdout}} stderr={{proc.stderr}}"
        assert proc.stdout.strip() == "[1, 2]"
    finally:
        sz._ACTIVE_CONFIG = None
        mgr.close()
"#
        ),
    );

    let out = repo.run(&[
        "--cold",
        "--no-subproc-zygote",
        "--python",
        &repo.python,
        "tests/test_mp_pool.py",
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
fn fork_server_bypasses_script_and_module_sys_modules_probes() {
    let repo = TempRepo::new("script_mod_probe");
    let py_src = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../python")
        .canonicalize()
        .unwrap();
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    );
    repo.write(
        "tests/test_probes.py",
        &format!(
            r#"
import json
import os
import subprocess
import sys
from pathlib import Path

sys.path.insert(0, {py_src:?})
from ryjin import _subproc_zygote as sz

def test_script_and_module_probes_skip_prewarmed_deps(tmp_path: Path) -> None:
    root = tmp_path / "proj"
    root.mkdir()
    (root / "pyproject.toml").write_text(
        '[project]\nname = "demo"\nversion = "0.1.0"\ndependencies = ["probe_prewarm_dep"]\n',
        encoding="utf-8",
    )
    script = root / "check_imports.py"
    script.write_text(
        "import json, sys\nprint(json.dumps({{'loaded': 'fractions' in sys.modules}}))\n",
        encoding="utf-8",
    )
    pkg = root / "probe_pkg"
    pkg.mkdir()
    (pkg / "__init__.py").write_text("", encoding="utf-8")
    (pkg / "entry.py").write_text(
        "import json, sys\nprint(json.dumps({{'loaded': 'fractions' in sys.modules}}))\n",
        encoding="utf-8",
    )

    assert sz._entrypoint_hazards(
        "script", str(script), str(root), dict(os.environ), str(root),
        isolated=False, ignore_env=False, need_fresh_hash_seed=False,
    ) == (True, False)
    assert sz._entrypoint_hazards(
        "m", "probe_pkg.entry", str(root), dict(os.environ), str(root),
        isolated=False, ignore_env=False, need_fresh_hash_seed=False,
    ) == (True, False)

    mgr = sz.SubprocZygoteManager(root, enabled=True, prewarm_cexts=["fractions"])
    try:
        cfg = mgr.prepare_config(prewarm_cexts=["fractions"], subproc_cov=False)
        mgr.start_control_loop()
        sz.install_popen_hook(cfg)
        s_out = subprocess.run(
            [sys.executable, str(script)],
            cwd=root,
            capture_output=True,
            text=True,
            check=True,
        )
        m_out = subprocess.run(
            [sys.executable, "-m", "probe_pkg.entry"],
            cwd=root,
            capture_output=True,
            text=True,
            check=True,
        )
        assert json.loads(s_out.stdout) == {{"loaded": False}}
        assert json.loads(m_out.stdout) == {{"loaded": False}}
    finally:
        sz._ACTIVE_CONFIG = None
        mgr.close()
"#
        ),
    );

    let out = repo.run(&[
        "--cold",
        "--no-subproc-zygote",
        "--python",
        &repo.python,
        "tests/test_probes.py",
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
fn hazard_scanner_unlocks_balanced_for_loop_finally_and_dynamic_setdefault() {
    let repo = TempRepo::new("hazard_unlock");
    repo.write(
        "tests/test_balanced.py",
        r#"
import sys
from types import ModuleType

def test_tuple_loop_cleanup() -> None:
    pkg = ModuleType("ephem_pkg")
    parent = ModuleType("ephem_parent")
    child_name = "ephem_parent.child"
    sys.modules[pkg.__name__] = pkg
    sys.modules[parent.__name__] = parent
    sys.modules[child_name] = ModuleType(child_name)
    for loaded_name in (pkg.__name__, child_name, parent.__name__):
        sys.modules.pop(loaded_name, None)

def test_starred_loop_cleanup() -> None:
    seeded = ["ephem_seed_a"]
    racing = ["ephem_race_a"]
    for loaded_name in seeded:
        sys.modules[loaded_name] = ModuleType(loaded_name)
    def fill() -> None:
        for loaded_name in racing:
            sys.modules[loaded_name] = ModuleType(loaded_name)
    fill()
    try:
        assert "ephem_seed_a" in sys.modules
    finally:
        for loaded_name in (*seeded, *racing):
            sys.modules.pop(loaded_name, None)
"#,
    );
    repo.write(
        "tests/test_finally_unmatched_pop.py",
        r#"
import sys

def test_finally_static_pop_and_dynamic_setdefault() -> None:
    kept = {}
    try:
        for name, mod in kept.items():
            sys.modules.setdefault(name, mod)
    finally:
        sys.modules.pop("ephem_literal", None)
"#,
    );
    repo.write(
        "tests/test_finally_copy_loop.py",
        r#"
import sys

def test_finally_sys_modules_copy_loop() -> None:
    try:
        pass
    finally:
        for name in tuple(sys.modules.copy()):
            if name == "ephem_absent":
                sys.modules.pop(name, None)
"#,
    );
    repo.write(
        "tests/test_unbalanced.py",
        r#"
import sys
from types import ModuleType

def test_leak_static_key() -> None:
    sys.modules["leaked_mod"] = ModuleType("leaked_mod")
"#,
    );
    repo.write(
        "tests/test_static_setdefault.py",
        r#"
import sys
from types import ModuleType

def test_static_setdefault() -> None:
    sys.modules.setdefault("leaked_sd", ModuleType("leaked_sd"))
"#,
    );

    let plan = repo.run(&["plan", "--json", "-n", "4", "tests"]);
    assert_eq!(
        plan.status.code(),
        Some(0),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&plan.stdout),
        String::from_utf8_lossy(&plan.stderr)
    );
    let val: Value = serde_json::from_slice(&plan.stdout).unwrap();
    let locked = val["stateful_order_locked_files"].as_u64().unwrap();
    assert_eq!(locked, 4, "plan json: {val}");
}

#[cfg(unix)]
#[test]
fn subprocess_branch_coverage_uses_local_events_and_shared_ml_cache() {
    let repo = TempRepo::new("subproc_cov_cache");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    );
    repo.write("src/demo/__init__.py", "");
    repo.write(
        "src/demo/calc.py",
        r#"
def classify(
    x: int,
    y: int,
) -> str:
    if (
        x > 0
        and y > 0
    ):
        return "pos"
    if x == 0:
        return "zero"
    return "neg"
"#,
    );
    repo.write(
        "tests/test_subproc_branch.py",
        r#"
import os
import subprocess
import sys
from pathlib import Path

def test_two_children_share_ml_cache() -> None:
    cache_dir = os.environ.get("RYJIN_COV_ML_CACHE_DIR", "")
    assert cache_dir and Path(cache_dir).is_dir()
    cases = (
        ("1", "2", "pos", False),
        ("0", "1", "zero", True),
        ("-1", "1", "neg", False),
    )
    for a, b, expected, force_direct in cases:
        p = subprocess.run(
            [
                sys.executable,
                "-c",
                "import sys; from demo.calc import classify; assert classify(int(sys.argv[1]), int(sys.argv[2])) == sys.argv[3]",
                a,
                b,
                expected,
            ],
            env={**os.environ, "PYTHONPATH": os.pathsep.join(filter(None, ("src", os.environ.get("PYTHONPATH", ""))))},
            start_new_session=force_direct,
            capture_output=True,
            text=True,
            check=False,
        )
        assert p.returncode == 0, f"stdout={p.stdout} stderr={p.stderr}"
    if hasattr(sys, "monitoring") and os.environ.get("RYJIN_FORCE_SETTRACE") != "1":
        ml_files = list(Path(cache_dir).glob("ml_*.marshal"))
        assert ml_files, "expected shared multiline header marshal cache files"
"#,
    );

    let out = repo.run(&[
        "--cold",
        "--cov=demo",
        "--cov-branch",
        "--cov-fail-under=100",
        "--cov-report=json",
        "--python",
        &repo.python,
        "tests/test_subproc_branch.py",
    ]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout={stdout}\nstderr={stderr}"
    );
    let cov_json: Value =
        serde_json::from_str(&fs::read_to_string(repo.path.join("coverage.json")).unwrap())
            .unwrap();
    let calc_summary = &cov_json["files"]["src/demo/calc.py"]["summary"];
    assert_eq!(calc_summary["percent_covered"].as_f64(), Some(100.0));
}
