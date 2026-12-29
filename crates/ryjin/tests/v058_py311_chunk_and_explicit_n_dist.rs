//! Regression tests for splitting order-locked files on explicit `-n <N>`,
//! emitting a one-line worker-cap reason note on stderr, and keeping Python 3.11
//! fresh frame-chunk padding transparent to tracebacks and recursion limits.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempRepo {
    path: PathBuf,
    python: String,
    stop_daemon: bool,
}

impl TempRepo {
    fn new(prefix: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("ryjin_v058_{prefix}_{}_{id}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        let python = std::env::var("RYJIN_TEST_PYTHON")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
                for rel in [".venv/bin/python", ".venv/Scripts/python.exe"] {
                    let cand = repo_root.join(rel);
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
        Self {
            path,
            python,
            stop_daemon: false,
        }
    }

    fn write(&self, rel: &str, content: &str) {
        let full = self.path.join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(full, content).unwrap();
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ryjin"));
        cmd.arg("run")
            .arg("--python")
            .arg(&self.python)
            .args(args)
            .current_dir(&self.path);
        cmd.output().expect("failed to execute ryjin")
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        if self.stop_daemon {
            let _ = Command::new(env!("CARGO_BIN_EXE_ryjin"))
                .args(["daemon", "stop", "--python", &self.python])
                .current_dir(&self.path)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn read_workers(path: &Path) -> BTreeSet<String> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

#[test]
fn explicit_n_splits_locked_file_and_cap_reason_note_respects_llm_mode() {
    let repo = TempRepo::new("explicit_n_split");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"demo\"\nversion = \"0\"\n",
    );
    let mut body = String::from(
        "import sys\nimport time\nfrom pathlib import Path\nfrom types import ModuleType\nimport pytest\n\nLOG = Path('workers.txt')\n\ndef _rec(wid: str) -> None:\n    time.sleep(0.05)\n    with LOG.open('a', encoding='utf-8') as fh:\n        fh.write(f'{wid}\\n')\n\ndef test_mutates_sys_modules(worker_id: str) -> None:\n    sys.modules['v058_temp_mod'] = ModuleType('v058_temp_mod')\n    _rec(worker_id)\n",
    );
    for i in 0..15 {
        body.push_str(&format!(
            "\ndef test_item_{i}(worker_id: str) -> None:\n    _rec(worker_id)\n"
        ));
    }
    repo.write("tests/test_locked.py", &body);

    let log_path = repo.path.join("workers.txt");

    // 1. Bare `ryjin` stays order-locked on 1 worker and prints the reason note.
    let _ = fs::remove_file(&log_path);
    let bare = repo.run(&["--cold", "tests/test_locked.py"]);
    assert_eq!(
        bare.status.code(),
        Some(0),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&bare.stdout),
        String::from_utf8_lossy(&bare.stderr)
    );
    let bare_stderr = String::from_utf8_lossy(&bare.stderr);
    assert!(
        bare_stderr.contains("ryjin: note: running with workers=1 (order-locked file(s)"),
        "expected order-locked reason note, got: {bare_stderr}"
    );
    assert_eq!(read_workers(&log_path).len(), 1);

    // 2. `--llm` suppresses the human note on stderr.
    let _ = fs::remove_file(&log_path);
    let llm_out = repo.run(&["--cold", "--llm", "tests/test_locked.py"]);
    assert_eq!(llm_out.status.code(), Some(0));
    let llm_stderr = String::from_utf8_lossy(&llm_out.stderr);
    assert!(
        !llm_stderr.contains("running with workers=1"),
        "--llm should suppress human worker-cap note, got: {llm_stderr}"
    );

    // 3. Explicit `-n 4` (without `--dist`) splits the single file across >= 2 workers.
    let _ = fs::remove_file(&log_path);
    let n4 = repo.run(&["--cold", "-n", "4", "tests/test_locked.py"]);
    assert_eq!(
        n4.status.code(),
        Some(0),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&n4.stdout),
        String::from_utf8_lossy(&n4.stderr)
    );
    let n4_workers = read_workers(&log_path);
    assert!(
        n4_workers.len() >= 2,
        "explicit -n 4 should split single locked file across >=2 workers, got {n4_workers:?}"
    );

    // 4. `@pytest.mark.xdist_group` without `--dist` stays pinned to 1 worker and prints its reason.
    repo.write(
        "tests/test_xgroup.py",
        r#"
import time
from pathlib import Path
import pytest

pytestmark = pytest.mark.xdist_group("solo_grp")
LOG = Path("xg_workers.txt")

@pytest.mark.parametrize("i", range(12))
def test_grp(i, worker_id):
    time.sleep(0.03)
    with LOG.open("a", encoding="utf-8") as fh:
        fh.write(f"{worker_id}\n")
"#,
    );
    let xg_log = repo.path.join("xg_workers.txt");
    let xg = repo.run(&["--cold", "-n", "4", "tests/test_xgroup.py"]);
    assert_eq!(
        xg.status.code(),
        Some(0),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&xg.stdout),
        String::from_utf8_lossy(&xg.stderr)
    );
    let xg_stderr = String::from_utf8_lossy(&xg.stderr);
    assert!(
        xg_stderr.contains(
            "running with workers=1 (single xdist_group; pass --dist=worksteal to split)"
        ),
        "expected xdist_group reason note, got: {xg_stderr}"
    );
    assert_eq!(read_workers(&xg_log).len(), 1);

    // 5. `--dist=no` with explicit `-n 2` still reports the worker-cap reason note.
    let _ = fs::remove_file(&log_path);
    let dist_no = repo.run(&[
        "--cold",
        "--backend",
        "fork",
        "-n",
        "2",
        "--dist=no",
        "tests/test_locked.py",
    ]);
    assert_eq!(
        dist_no.status.code(),
        Some(0),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&dist_no.stdout),
        String::from_utf8_lossy(&dist_no.stderr)
    );
    let dist_no_stderr = String::from_utf8_lossy(&dist_no.stderr);
    assert!(
        dist_no_stderr.contains("running with workers=1 (--dist=no)"),
        "expected --dist=no reason note, got: {dist_no_stderr}"
    );
    assert_eq!(read_workers(&log_path).len(), 1);
}

#[test]
fn warm_plan_cache_distinguishes_bare_and_explicit_n() {
    let mut repo = TempRepo::new("warm_explicit_n");
    repo.stop_daemon = true;
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"demo\"\nversion = \"0\"\n",
    );
    let mut body = String::from(
        "import sys\nimport time\nfrom pathlib import Path\nfrom types import ModuleType\n\nLOG = Path('workers.txt')\n\ndef _rec(wid: str) -> None:\n    time.sleep(0.04)\n    with LOG.open('a', encoding='utf-8') as fh:\n        fh.write(f'{wid}\\n')\n\ndef test_mutates_sys_modules(worker_id: str) -> None:\n    sys.modules['v058_warm_mod'] = ModuleType('v058_warm_mod')\n    _rec(worker_id)\n",
    );
    for i in 0..15 {
        body.push_str(&format!(
            "\ndef test_item_{i}(worker_id: str) -> None:\n    _rec(worker_id)\n"
        ));
    }
    repo.write("tests/test_warm_locked.py", &body);
    let log_path = repo.path.join("workers.txt");

    let plan_out = Command::new(env!("CARGO_BIN_EXE_ryjin"))
        .args([
            "plan",
            "--json",
            "--python",
            &repo.python,
            "tests/test_warm_locked.py",
        ])
        .current_dir(&repo.path)
        .output()
        .expect("failed to execute ryjin plan");
    assert_eq!(
        plan_out.status.code(),
        Some(0),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&plan_out.stdout),
        String::from_utf8_lossy(&plan_out.stderr)
    );
    let plan_json: serde_json::Value =
        serde_json::from_slice(&plan_out.stdout).expect("invalid ryjin plan JSON");
    let bare_workers = plan_json["workers"].as_u64().unwrap_or(0);
    assert!(
        bare_workers >= 2,
        "expected bare plan to resolve >= 2 workers, got {plan_json}"
    );
    let bare_workers_str = bare_workers.to_string();

    let bare = repo.run(&["--warm", "tests/test_warm_locked.py"]);
    assert_eq!(bare.status.code(), Some(0));
    assert_eq!(read_workers(&log_path).len(), 1);

    let _ = fs::remove_file(&log_path);
    let explicit = repo.run(&[
        "--warm",
        "-n",
        &bare_workers_str,
        "tests/test_warm_locked.py",
    ]);
    assert_eq!(explicit.status.code(), Some(0));
    let explicit_workers = read_workers(&log_path);
    assert!(
        explicit_workers.len() >= 2,
        "warm explicit -n {bare_workers_str} must not reuse bare plan cache entry: {explicit_workers:?}"
    );
}

#[test]
fn py311_chunk_padding_hides_frames_and_preserves_recursion_limit() {
    let repo = TempRepo::new("py311_chunk_tb");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"demo\"\nversion = \"0\"\n",
    );
    repo.write(
        "tests/test_rec.py",
        r#"
def _recurse(n: int) -> int:
    if n <= 0:
        return 0
    return 1 + _recurse(n - 1)

def test_deep_recursion():
    assert _recurse(980) == 980
"#,
    );
    let rec_out = repo.run(&[
        "--cold",
        "--backend",
        "fork",
        "-n",
        "1",
        "tests/test_rec.py",
    ]);
    assert_eq!(
        rec_out.status.code(),
        Some(0),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&rec_out.stdout),
        String::from_utf8_lossy(&rec_out.stderr)
    );

    repo.write(
        "tests/test_fail.py",
        r#"
def test_boom():
    raise RuntimeError("boom")
"#,
    );
    let fail_out = repo.run(&[
        "--cold",
        "--backend",
        "fork",
        "-n",
        "1",
        "tests/test_fail.py",
    ]);
    assert_eq!(fail_out.status.code(), Some(1));
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&fail_out.stdout),
        String::from_utf8_lossy(&fail_out.stderr)
    );
    assert!(
        !combined.contains("_call_on_fresh_py311_chunk") && !combined.contains("def _pad("),
        "internal frame-chunk padding leaked into traceback:\n{combined}"
    );
}
