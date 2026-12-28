//! Regression tests for Python 3.15 Mapping `_inline_cache_entries` handling,
//! worker `__main__` isolation for `multiprocessing.spawn`, `xdist_group` affinity
//! with custom session fixtures under `--dist=worksteal`, and `-s` / `-P` handling
//! in `_subproc_zygote`.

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
        let path =
            std::env::temp_dir().join(format!("ryjin_v055_{prefix}_{}_{id}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        let python = std::env::var("RYJIN_TEST_PYTHON")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
                for rel in [
                    ".venv/bin/python",
                    ".venv/Scripts/python.exe",
                    "/tmp/dcg-ryjin-test/.venv/bin/python",
                ] {
                    let cand = if Path::new(rel).is_absolute() {
                        PathBuf::from(rel)
                    } else {
                        repo_root.join(rel)
                    };
                    if cand.exists()
                        && Command::new(&cand)
                            .args(["-c", "import pytest"])
                            .stdout(Stdio::null())
                            .stderr(Stdio::null())
                            .status()
                            .map(|s| s.success())
                            .unwrap_or(false)
                    {
                        return cand.to_string_lossy().to_string();
                    }
                }
                if Command::new("python3")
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
            .arg("--python")
            .arg(&self.python)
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

#[test]
fn inline_cache_entries_accept_non_dict_mapping_like_py315_frozendict() {
    let repo = TempRepo::new("frozendict_mapping");
    let host_src_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let host_path = host_src_dir.join("zygote_host.py");
    let script = format!(
        r##"
from collections.abc import Mapping
import opcode
import sys
import types

sys.path.insert(0, {host_src_dir:?})
import zygote_host as zh

class FrozenDictShim(Mapping):
    def __init__(self, data):
        self._data = dict(data)
    def __getitem__(self, key):
        return self._data[key]
    def __iter__(self):
        return iter(self._data)
    def __len__(self):
        return len(self._data)

orig_ice = getattr(opcode, "_inline_cache_entries", None)
if isinstance(orig_ice, Mapping):
    as_dict = dict(orig_ice)
    try:
        opcode._inline_cache_entries = as_dict
        expected = zh._build_branch_step_size_table()
        opcode._inline_cache_entries = FrozenDictShim(as_dict)
        actual = zh._build_branch_step_size_table()
        assert actual == expected
        assert len(actual) == 256
    finally:
        opcode._inline_cache_entries = orig_ice

    # Verify the embedded worker coverage step-size builder also checks Mapping.
    host_src = open({host_path:?}, encoding="utf-8").read()
    assert "isinstance(_ice, dict)" not in host_src
    assert "isinstance(ice, dict)" not in host_src
    assert "isinstance(_ice, _Mapping)" in host_src
    assert "isinstance(ice, Mapping)" in host_src
"##
    );
    let out = Command::new(&repo.python)
        .args(["-c", &script])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "frozendict mapping check failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn multiprocessing_spawn_does_not_reimport_zygote_host_as_mp_main() {
    let repo = TempRepo::new("mp_spawn_main");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    );
    repo.write(
        "tests/test_mp_spawn.py",
        r#"
from concurrent.futures import ProcessPoolExecutor
import multiprocessing
import sys

def _child_main_file() -> str | None:
    mp_main = sys.modules.get("__mp_main__")
    val = getattr(mp_main, "__file__", None)
    return None if val is None else str(val)

def test_spawn_child_has_no_host_mp_main() -> None:
    main_mod = sys.modules.get("__main__")
    assert getattr(main_mod, "__file__", None) is None
    with ProcessPoolExecutor(1, mp_context=multiprocessing.get_context("spawn")) as pool:
        child_file = pool.submit(_child_main_file).result(timeout=20)
    assert child_file is None
"#,
    );
    for args in [
        &["-n", "1", "--cold", "tests/test_mp_spawn.py"][..],
        &["-n", "2", "--cold", "tests/test_mp_spawn.py"][..],
    ] {
        let out = repo.run(args);
        assert!(
            out.status.success(),
            "args={args:?} failed:\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[cfg(unix)]
#[test]
fn worksteal_keeps_xdist_group_with_custom_session_fixture_on_one_worker() {
    let repo = TempRepo::new("xdist_group_session");
    let setup_log = repo.path.join("setup.log");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    );
    repo.write(
        "tests/test_grouped_session.py",
        &format!(
            r#"
from pathlib import Path
import time
import pytest

LOG = Path({setup_log:?})
GROUP = pytest.mark.xdist_group("expensive")

@pytest.fixture(scope="session")
def expensive_session() -> str:
    with LOG.open("a", encoding="utf-8") as fh:
        fh.write("setup\n")
    time.sleep(0.05)
    return "ok"

@GROUP
@pytest.mark.parametrize("idx", range(12))
def test_uses_expensive_session(idx: int, expensive_session: str) -> None:
    assert expensive_session == "ok"
    assert idx >= 0
"#
        ),
    );
    let out = repo.run(&[
        "-n",
        "4",
        "--dist=worksteal",
        "--cold",
        "tests/test_grouped_session.py",
    ]);
    assert!(
        out.status.success(),
        "grouped session test failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let lines: Vec<String> = fs::read_to_string(&setup_log)
        .unwrap()
        .lines()
        .map(ToOwned::to_owned)
        .collect();
    assert_eq!(
        lines.len(),
        1,
        "expected expensive session fixture setup once across xdist_group, got {lines:?}"
    );
}

#[cfg(unix)]
#[test]
fn subproc_zygote_supports_no_user_site_and_safe_path_flags() {
    let repo = TempRepo::new("subproc_s_p");
    let py_src = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../python")
        .canonicalize()
        .unwrap();
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    );
    repo.write(
        "tests/test_subproc_flags.py",
        &format!(
            r#"
import os
import site
import subprocess
import sys
from pathlib import Path

sys.path.insert(0, {py_src:?})
from ryjin import _subproc_zygote as sz

def test_parse_s_and_p_flags(tmp_path: Path) -> None:
    parsed = sz._parse_python_command([sys.executable, "-s", "-P", "-c", "print(1)"])
    assert parsed is not None
    isolated, ignore_env, unbuf, no_bc, no_user_site, safe_path, warnopts, mode, target, extra = parsed
    assert isolated is False
    assert ignore_env is False
    assert no_user_site is True
    assert safe_path is True
    assert mode == "c"
    assert target == "print(1)"
    assert extra == []

def test_s_p_exec_matches_cpython_and_falls_back_on_sys_flags(tmp_path: Path) -> None:
    env = {{k: v for k, v in os.environ.items() if not k.startswith("PYTHON")}}
    env["PYTHONHASHSEED"] = "0"

    code_path = "import os, sys; print(sys.path[0] == '', os.environ.get('PYTHONHASHSEED'))"
    with subprocess.Popen(
        [sys.executable, "-s", "-P", "-c", code_path],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        env=env,
        cwd=str(tmp_path),
    ) as proc:
        out, err = proc.communicate(timeout=15)
        assert proc.returncode == 0, err
        assert out.strip() == "False 0"
        if not getattr(site, "ENABLE_USER_SITE", False):
            assert getattr(proc, "_zygote_mode", False) is True
        else:
            assert getattr(proc, "_zygote_mode", False) is False

    code_flags = (
        "import subprocess, sys; "
        "print(sys.flags.no_user_site, sys.flags.safe_path, subprocess._args_from_interpreter_flags())"
    )
    with subprocess.Popen(
        [sys.executable, "-s", "-P", "-c", code_flags],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        env=env,
        cwd=str(tmp_path),
    ) as proc:
        out, err = proc.communicate(timeout=15)
        assert proc.returncode == 0, err
        assert out.strip() == "1 True ['-s', '-P']"
        assert getattr(proc, "_zygote_mode", False) is True

    # Script mode with -P must not prepend the script directory to sys.path.
    script_file = tmp_path / "helper_script.py"
    script_file.write_text(
        "import os, sys\n"
        "here = os.path.realpath(os.path.dirname(os.path.abspath(__file__)))\n"
        "print(os.path.realpath(sys.path[0]) == here if sys.path else False)\n",
        encoding="utf-8",
    )
    with subprocess.Popen(
        [sys.executable, "-s", "-P", str(script_file)],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        env=env,
        cwd=str(tmp_path),
    ) as proc:
        out, err = proc.communicate(timeout=15)
        assert proc.returncode == 0, err
        assert out.strip() == "False"
        if not getattr(site, "ENABLE_USER_SITE", False):
            assert getattr(proc, "_zygote_mode", False) is True
"#
        ),
    );
    let out = repo.run(&["-n", "1", "--cold", "tests/test_subproc_flags.py"]);
    assert!(
        out.status.success(),
        "subproc -s -P test failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[cfg(unix)]
#[test]
fn parallel_workers_do_not_hoard_next_unit_and_preserve_session_fixture() {
    let repo = TempRepo::new("no_hoard_session");
    let setup_log = repo.path.join("session_setup.log");
    let slow_log = repo.path.join("slow_pids.log");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    );
    repo.write(
        "tests/test_parallel_session.py",
        &format!(
            r#"
import os
from pathlib import Path
import time
import pytest

SETUP_LOG = Path({setup_log:?})
SLOW_LOG = Path({slow_log:?})

@pytest.fixture(scope="session")
def worker_session() -> int:
    pid = os.getpid()
    with SETUP_LOG.open("a", encoding="utf-8") as fh:
        fh.write(f"{{pid}}\n")
    return pid

@pytest.mark.parametrize("idx", range(4))
def test_slow_unit(idx: int, worker_session: int) -> None:
    with SLOW_LOG.open("a", encoding="utf-8") as fh:
        fh.write(f"{{idx}}:{{worker_session}}\n")
    time.sleep(0.35)

@pytest.mark.parametrize("idx", range(4))
def test_fast_unit(idx: int, worker_session: int) -> None:
    assert worker_session > 0
    time.sleep(0.01)
"#
        ),
    );
    let out = repo.run(&[
        "-n",
        "4",
        "--dist=worksteal",
        "--cold",
        "tests/test_parallel_session.py",
    ]);
    assert!(
        out.status.success(),
        "parallel session test failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let setup_pids: Vec<String> = fs::read_to_string(&setup_log)
        .unwrap()
        .lines()
        .map(ToOwned::to_owned)
        .collect();
    let unique_setup: std::collections::BTreeSet<_> = setup_pids.iter().collect();
    assert_eq!(
        setup_pids.len(),
        unique_setup.len(),
        "expected session fixture setup once per worker PID, got {setup_pids:?}"
    );
    let slow_pids: std::collections::BTreeSet<String> = fs::read_to_string(&slow_log)
        .unwrap()
        .lines()
        .filter_map(|line| line.split_once(':').map(|(_, pid)| pid.to_string()))
        .collect();
    assert_eq!(
        slow_pids.len(),
        4,
        "expected 4 slow units to spread across 4 workers without hoarding, got {slow_pids:?}"
    );
}

#[test]
fn zygote_host_main_has_spec_loader_for_caller_frame_warnings() {
    let repo = TempRepo::new("spec_loader_warn");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    );
    repo.write(
        "tests/test_warn.py",
        r#"
import sys
import warnings
import pytest

def warn_for_caller() -> None:
    frame = sys._getframe(2)
    warnings.warn_explicit(
        "the one warning",
        DeprecationWarning,
        frame.f_code.co_filename,
        frame.f_lineno,
        module_globals=frame.f_globals,
    )

def test_caller_frame_warning() -> None:
    with pytest.warns(DeprecationWarning) as record:
        warn_for_caller()
    assert [str(w.message) for w in record] == ["the one warning"]
"#,
    );
    for use_wrapper in [false, true] {
        let cf = repo.path.join("tests/conftest.py");
        if use_wrapper {
            repo.write(
                "tests/conftest.py",
                "import pytest\n\n@pytest.hookimpl(wrapper=True)\ndef pytest_runtest_call(item):\n    return (yield)\n",
            );
        } else {
            let _ = fs::remove_file(&cf);
        }
        let out = repo.run(&["-n", "1", "--cold", "tests/test_warn.py"]);
        assert!(
            out.status.success(),
            "wrapper={use_wrapper} failed:\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[cfg(unix)]
#[test]
fn single_parametrized_function_400_cases_uses_all_workers() {
    let repo = TempRepo::new("sym_400_workers");
    let host_src_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    );
    repo.write(
        "tests/test_many.py",
        r#"
import pytest

@pytest.mark.parametrize("i", range(400))
def test_work(i: int) -> None:
    assert i >= 0
"#,
    );
    let script = format!(
        r#"
import pathlib, sys
sys.path.insert(0, {host_src_dir:?})
import zygote_host as zh
plan = zh._build_session_and_plan(
    root=pathlib.Path({:?}),
    targets=["tests/test_many.py"],
    keyword=None,
    markexpr=None,
    zero_assert_files=[],
    n_workers=4,
    dist="worksteal",
)
units = plan["units"]
assert len(units) >= 16, f"expected >=16 slices for 400 cases at -n 4, got {{len(units)}}"
"#,
        repo.path
    );
    let out = Command::new(&repo.python)
        .args(["-c", &script])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "sym slicing failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[cfg(unix)]
#[test]
fn multi_xdist_group_same_module_preserves_module_fixture() {
    let repo = TempRepo::new("shared_mod_xgroup");
    let setup_log = repo.path.join("mod_setup.log");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    );
    repo.write(
        "tests/test_shared_mod.py",
        &format!(
            r#"
import os
from pathlib import Path
import time
import pytest

LOG = Path({setup_log:?})

@pytest.fixture(scope="module")
def mod_fx() -> int:
    with LOG.open("a", encoding="utf-8") as fh:
        fh.write(f"{{os.getpid()}}\n")
    return os.getpid()

@pytest.mark.xdist_group("g1")
def test_g1(mod_fx: int) -> None:
    assert mod_fx > 0
    time.sleep(0.05)

@pytest.mark.xdist_group("g2")
def test_g2(mod_fx: int) -> None:
    assert mod_fx > 0
    time.sleep(0.05)

@pytest.mark.xdist_group("g3")
def test_g3(mod_fx: int) -> None:
    assert mod_fx > 0
    time.sleep(0.05)

@pytest.mark.xdist_group("g4")
def test_g4(mod_fx: int) -> None:
    assert mod_fx > 0
    time.sleep(0.05)
"#
        ),
    );
    let out = repo.run(&[
        "-n",
        "2",
        "--backend",
        "fork",
        "--cold",
        "tests/test_shared_mod.py",
    ]);
    assert!(
        out.status.success(),
        "shared module xdist_group test failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let lines: Vec<String> = fs::read_to_string(&setup_log)
        .unwrap()
        .lines()
        .map(ToOwned::to_owned)
        .collect();
    let unique: std::collections::BTreeSet<_> = lines.iter().collect();
    assert_eq!(
        lines.len(),
        unique.len(),
        "expected module fixture setup at most once per worker, got {lines:?}"
    );
    assert!(lines.len() <= 2, "expected <=2 setups, got {lines:?}");
}
