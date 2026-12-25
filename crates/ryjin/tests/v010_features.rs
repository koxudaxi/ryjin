//! End-to-end integration tests for `ryjin v0.1.0` features across CLI, daemon,
//! coverage, `--llm`, `--locals`, `--probe`, `--dap`, `dev`, `attach`, and `ryjin.pydantic_ai`.

use serde_json::Value;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempRepo {
    path: PathBuf,
    python: String,
    tcp: bool,
    stop_daemon: bool,
}

impl TempRepo {
    fn new(prefix: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("ryjin_v010_{prefix}_{}_{id}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        let python = std::env::var("RYJIN_TEST_PYTHON")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                let dcg_py = Path::new("/Users/koudai/dcg-remote/bench/.venv/bin/python");
                if dcg_py.exists() {
                    dcg_py.to_string_lossy().to_string()
                } else if cfg!(windows) {
                    "python".to_string()
                } else {
                    "python3".to_string()
                }
            });
        Self {
            path,
            python,
            tcp: false,
            stop_daemon: false,
        }
    }

    fn write(&self, rel: &str, content: &str) {
        let p = self.path.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(p, content).unwrap();
    }

    fn bin() -> PathBuf {
        PathBuf::from(env!("CARGO_BIN_EXE_ryjin"))
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(Self::bin());
        c.arg("--root")
            .arg(&self.path)
            .args(args)
            .stdin(Stdio::null());
        if self.tcp {
            c.env("RYJIN_DAEMON_TRANSPORT", "tcp");
        }
        c
    }

    fn run(&self, args: &[&str]) -> std::process::Output {
        self.cmd(args).output().expect("failed to run ryjin")
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        if self.stop_daemon {
            let mut c = Command::new(Self::bin());
            c.arg("--root")
                .arg(&self.path)
                .args(["daemon", "stop", "--python", &self.python]);
            if self.tcp {
                c.env("RYJIN_DAEMON_TRANSPORT", "tcp");
            }
            let _ = c.output();
        }
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn parse_jsonl(stdout: &[u8]) -> Vec<Value> {
    String::from_utf8_lossy(stdout)
        .lines()
        .filter_map(|ln| serde_json::from_str::<Value>(ln).ok())
        .collect()
}

#[test]
fn omitted_run_and_passthrough_work() {
    let repo = TempRepo::new("cli_pt");
    repo.write(
        "tests/test_sample.py",
        "def test_alpha():\n    print('HELLO_CAPTURED')\n    assert 1 == 1\n\ndef test_beta():\n    assert 2 == 2\n",
    );

    // Omitted `run` with `-k` and `-n auto`
    let out = repo.run(&[
        "-k",
        "alpha",
        "-n",
        "auto",
        "--cold",
        "--llm",
        "--python",
        &repo.python,
    ]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let evs = parse_jsonl(&out.stdout);
    let summary = evs.iter().find(|e| e["t"] == "summary").unwrap();
    assert_eq!(summary["passed"].as_u64(), Some(1));

    // `-s` triggers single-process pytest passthrough and prints stdout directly
    let pt = repo.run(&[
        "-s",
        "tests/test_sample.py",
        "-k",
        "alpha",
        "--python",
        &repo.python,
    ]);
    assert!(
        pt.status.success(),
        "{}",
        String::from_utf8_lossy(&pt.stderr)
    );
    assert!(String::from_utf8_lossy(&pt.stdout).contains("HELLO_CAPTURED"));
}

#[test]
fn hard_timeout_terminates_hung_worker() {
    let repo = TempRepo::new("timeout");
    repo.write(
        "tests/test_hang.py",
        "import time\n\ndef test_hang():\n    time.sleep(30)\n",
    );
    let start = std::time::Instant::now();
    let out = repo.run(&[
        "--timeout",
        "0.5",
        "--backend",
        "fork",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--python",
        &repo.python,
    ]);
    assert!(!out.status.success());
    assert!(
        start.elapsed().as_secs_f64() < 10.0,
        "timeout did not reap promptly"
    );
    let evs = parse_jsonl(&out.stdout);
    let summary = evs.iter().find(|e| e["t"] == "summary").unwrap();
    assert_eq!(summary["timed_out"].as_bool(), Some(true));
}

#[test]
fn shards_are_disjoint_and_complete() {
    let repo = TempRepo::new("shard");
    for i in 0..6 {
        repo.write(
            &format!("tests/test_s{i}.py"),
            &format!("def test_case_{i}():\n    assert {i} == {i}\n"),
        );
    }
    let s1 = repo.run(&[
        "--shard",
        "1/2",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--python",
        &repo.python,
    ]);
    let s2 = repo.run(&[
        "--splits",
        "2",
        "--group",
        "2",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--python",
        &repo.python,
    ]);
    assert!(s1.status.success() && s2.status.success());
    let p1 = parse_jsonl(&s1.stdout)
        .into_iter()
        .find(|e| e["t"] == "summary")
        .unwrap()["passed"]
        .as_u64()
        .unwrap();
    let p2 = parse_jsonl(&s2.stdout)
        .into_iter()
        .find(|e| e["t"] == "summary")
        .unwrap()["passed"]
        .as_u64()
        .unwrap();
    assert_eq!(p1 + p2, 6);
    assert!(p1 > 0 && p2 > 0);
}

#[test]
fn randomly_seed_preserves_stateful_module_order() {
    let repo = TempRepo::new("rand_seed");
    repo.write(
        "tests/test_stateful.py",
        "STATE = []\n\ndef test_step_1():\n    global STATE\n    STATE.append(1)\n    assert STATE == [1]\n\ndef test_step_2():\n    global STATE\n    STATE.append(2)\n    assert STATE == [1, 2]\n",
    );
    let out = repo.run(&[
        "--randomly-seed",
        "42",
        "--backend",
        "fork",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--python",
        &repo.python,
    ]);
    assert!(
        out.status.success(),
        "stateful order broken: {} {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn doctor_plan_and_watch_subcommands_work() {
    let mut repo = TempRepo::new("doctor_plan");
    repo.stop_daemon = true;
    repo.write(
        "tests/test_no_assert.py",
        "def test_empty():\n    x = 1\n    _ = x\n",
    );
    repo.write("tests/test_os.py", "import os\n\ndef test_env(monkeypatch):\n    monkeypatch.setenv('A', '1')\n    assert os.environ['A'] == '1'\n");

    let doc = repo.run(&["doctor", "--json"]);
    assert!(doc.status.success());
    let dv: Value = serde_json::from_slice(&doc.stdout).unwrap();
    assert_eq!(dv["total_test_files"].as_u64(), Some(2));
    assert_eq!(dv["zero_assert_test_files"].as_u64(), Some(1));
    assert_eq!(dv["recommended_backend"].as_str(), Some("fork"));

    let plan = repo.run(&["plan", "--shard", "1/2", "--json"]);
    assert!(plan.status.success());
    let pv: Value = serde_json::from_slice(&plan.stdout).unwrap();
    assert_eq!(pv["shards"].as_array().unwrap().len(), 2);

    let watch = repo.run(&[
        "watch",
        "--max-cycles",
        "1",
        "--llm",
        "-n",
        "1",
        "--python",
        &repo.python,
    ]);
    assert!(
        watch.status.success(),
        "{}",
        String::from_utf8_lossy(&watch.stderr)
    );
    let evs = parse_jsonl(&watch.stdout);
    assert!(
        evs.iter()
            .any(|e| e["t"] == "summary" && e["passed"].as_u64() == Some(2))
    );
}

#[test]
fn tcp_daemon_transport_works_end_to_end() {
    let mut repo = TempRepo::new("tcp_daemon");
    repo.tcp = true;
    repo.stop_daemon = true;
    repo.write(
        "tests/test_tcp.py",
        "def test_tcp_ok():\n    assert 3 * 3 == 9\n",
    );

    let start = repo.run(&["daemon", "start", "--python", &repo.python]);
    assert!(
        start.status.success(),
        "{}",
        String::from_utf8_lossy(&start.stderr)
    );
    assert!(String::from_utf8_lossy(&start.stdout).contains("endpoint.json"));

    let run = repo.run(&["-n", "1", "--llm", "--python", &repo.python]);
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    let st = repo.run(&["daemon", "status", "--python", &repo.python]);
    assert!(st.status.success());
    let sv: Value = serde_json::from_slice(&st.stdout).unwrap();
    assert_eq!(sv["ok"].as_bool(), Some(true));
}

#[test]
fn builtin_benchmark_fixture_runs_without_pytest_benchmark() {
    let repo = TempRepo::new("bench_fix");
    repo.write(
        "tests/test_bench.py",
        "def add(a, b):\n    return a + b\n\ndef test_bench_call(benchmark):\n    assert benchmark(add, 2, 3) == 5\n\ndef test_bench_pedantic(benchmark):\n    res = benchmark.pedantic(add, args=(4, 6), rounds=3, iterations=2)\n    assert res == 10\n",
    );
    let out = repo.run(&[
        "--benchmark-disable",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--python",
        &repo.python,
    ]);
    assert!(
        out.status.success(),
        "{} {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let sum = parse_jsonl(&out.stdout)
        .into_iter()
        .find(|e| e["t"] == "summary")
        .unwrap();
    assert_eq!(sum["passed"].as_u64(), Some(2));
}

#[test]
fn coverage_reports_fail_under_and_subprocess_spool_merge() {
    let repo = TempRepo::new("cov_spool");
    repo.write("pkg/__init__.py", "");
    repo.write(
        "pkg/calc.py",
        "def used(x):\n    return x + 1\n\ndef unused(x):\n    return x - 1\n",
    );
    repo.write("pkg/cli.py", "print('ran cli')\n");
    repo.write(
        "tests/test_calc.py",
        "import subprocess, sys\nfrom pkg.calc import used\n\ndef test_used():\n    assert used(1) == 2\n\ndef test_cli():\n    res = subprocess.run([sys.executable, 'pkg/cli.py'], check=True, capture_output=True)\n    assert b'ran cli' in res.stdout\n",
    );

    let out = repo.run(&[
        "--cov",
        "--cov-report=term-missing",
        "--cov-report=xml:cov.xml",
        "--cov-report=lcov:cov.lcov",
        "--cov-report=json:cov.json",
        "--cov-fail-under",
        "99.0",
        "--cold",
        "-n",
        "1",
        "--backend",
        "fork",
        "--python",
        &repo.python,
    ]);
    // Must exit non-zero because `unused` is uncovered (< 99%)
    assert_eq!(
        out.status.code(),
        Some(2),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert!(repo.path.join("cov.xml").is_file());
    assert!(repo.path.join("cov.lcov").is_file());
    let cov_json: Value =
        serde_json::from_str(&fs::read_to_string(repo.path.join("cov.json")).unwrap()).unwrap();
    let cli_exec = cov_json["files"]["pkg/cli.py"]["executed_lines"]
        .as_array()
        .unwrap();
    assert!(
        !cli_exec.is_empty(),
        "subprocess coverage must merge into parent"
    );

    // Verify dynamic reachability edge connects `pkg/cli.py` to `tests/test_calc.py`
    let aff = repo.run(&["affected", "--changed", "pkg/cli.py", "--json"]);
    assert!(aff.status.success());
    let av: Value = serde_json::from_slice(&aff.stdout).unwrap();
    let files: Vec<&str> = av["affected_test_files"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|x| x.as_str())
        .collect();
    assert!(files.contains(&"tests/test_calc.py"), "got {files:?}");
}

#[test]
fn llm_frame_elision_redaction_locals_and_probe() {
    let repo = TempRepo::new("llm_probe");
    repo.write("pkg/__init__.py", "");
    repo.write(
        "pkg/mod.py",
        "def compute(amount, api_key):\n    total = amount * 2\n    return total\n\nclass Worker:\n    def run(self, user, auth_token):\n        meta = {'k': 'v' * 400, 'secret': 's3cr3t', 'nested': {'a': {'b': {'c': 1}}}}\n        return meta['k']\n",
    );
    repo.write(
        "tests/test_inspect.py",
        "from pkg.mod import compute, Worker\n\ndef test_fail_locals():\n    api_key = 'sk-super-secret'\n    payload = {'auth_token': 'tok-123', 'big': 'x' * 500}\n    val = compute(5, api_key)\n    assert val == 999\n\ndef test_probe_target():\n    assert len(Worker().run('alice', 'tok-xyz')) == 400\n",
    );

    // 1. `--llm --locals` on failing test
    let fail_out = repo.run(&[
        "-k",
        "test_fail_locals",
        "--llm",
        "--locals",
        "--cold",
        "-n",
        "1",
        "--python",
        &repo.python,
    ]);
    assert!(!fail_out.status.success());
    let evs = parse_jsonl(&fail_out.stdout);
    let fail_ev = evs
        .iter()
        .find(|e| e["t"] == "fail")
        .expect("expected fail event");
    let msg = fail_ev["msg"].as_str().unwrap_or("");
    assert!(
        !msg.contains("_pytest/"),
        "3rd-party frame leaked into --llm msg: {msg}"
    );
    let locals_str = fail_ev["locals"].to_string();
    assert!(
        !locals_str.contains("sk-super-secret"),
        "secret leaked: {locals_str}"
    );
    assert!(
        !locals_str.contains("tok-123"),
        "nested secret leaked: {locals_str}"
    );
    assert!(
        locals_str.contains("[REDACTED]"),
        "expected [REDACTED] in {locals_str}"
    );

    // 2. `--probe module:qualname` coexisting with `--cov`
    let p_fn = repo.run(&[
        "-k",
        "test_probe_target",
        "--llm",
        "--cov",
        "--probe",
        "pkg.mod:Worker.run",
        "--vars",
        "user,auth_token",
        "--max-hits",
        "1",
        "--cold",
        "-n",
        "1",
        "--python",
        &repo.python,
    ]);
    assert!(
        p_fn.status.success(),
        "{} {}",
        String::from_utf8_lossy(&p_fn.stdout),
        String::from_utf8_lossy(&p_fn.stderr)
    );
    let pevs = parse_jsonl(&p_fn.stdout);
    let probe = pevs
        .iter()
        .find(|e| e["t"] == "probe")
        .expect("expected probe event");
    assert_eq!(probe["locals"]["user"]["value"].as_str(), Some("'alice'"));
    assert_eq!(
        probe["locals"]["auth_token"]["value"].as_str(),
        Some("[REDACTED]")
    );

    // 3. `--probe file.py:line`
    let mod_abs = repo.path.join("pkg/mod.py");
    let target_spec = format!("{}:3", mod_abs.display());
    let p_ln = repo.run(&[
        "-k",
        "test_fail_locals",
        "--llm",
        "--probe",
        &target_spec,
        "--vars",
        "total,api_key",
        "--cold",
        "-n",
        "1",
        "--python",
        &repo.python,
    ]);
    let ln_evs = parse_jsonl(&p_ln.stdout);
    let ln_probe = ln_evs
        .iter()
        .find(|e| e["t"] == "probe")
        .expect("expected line probe event");
    assert_eq!(ln_probe["locals"]["total"]["value"].as_str(), Some("10"));
    assert_eq!(
        ln_probe["locals"]["api_key"]["value"].as_str(),
        Some("[REDACTED]")
    );
}

fn dap_send(stream: &mut TcpStream, msg: &Value) {
    let raw = serde_json::to_vec(msg).unwrap();
    write!(stream, "Content-Length: {}\r\n\r\n", raw.len()).unwrap();
    stream.write_all(&raw).unwrap();
    stream.flush().unwrap();
}

fn dap_recv(reader: &mut BufReader<TcpStream>) -> Value {
    let mut content_len = 0usize;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some(rest) = trimmed.strip_prefix("Content-Length:") {
            content_len = rest.trim().parse().unwrap();
        }
    }
    let mut body = vec![0u8; content_len];
    reader.read_exact(&mut body).unwrap();
    serde_json::from_slice(&body).unwrap()
}

#[test]
fn watch_dap_hits_breakpoint_with_coverage_enabled() {
    let repo = TempRepo::new("dap");
    repo.write(
        "tests/test_dbg.py",
        "def calc(x):\n    y = x + 10\n    return y\n\ndef test_calc():\n    assert calc(5) == 15\n",
    );

    struct ChildGuard(std::process::Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let mut guard = ChildGuard(
        repo.cmd(&[
            "watch",
            "--dap",
            "127.0.0.1:0",
            "--cov",
            "--python",
            &repo.python,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn ryjin watch --dap"),
    );

    let mut stdout = BufReader::new(guard.0.stdout.take().unwrap());
    let mut first_line = String::new();
    stdout.read_line(&mut first_line).unwrap();
    let addr = first_line
        .trim()
        .strip_prefix("ryjin dap: listening on ")
        .expect("expected DAP listening banner")
        .to_string();

    let mut stream = TcpStream::connect(&addr).unwrap();
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(10)))
        .unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());

    dap_send(
        &mut stream,
        &serde_json::json!({"seq": 1, "type": "request", "command": "initialize", "arguments": {}}),
    );
    let _init = dap_recv(&mut reader);
    let bp_file = repo.path.join("tests/test_dbg.py").canonicalize().unwrap();
    dap_send(
        &mut stream,
        &serde_json::json!({
            "seq": 2,
            "type": "request",
            "command": "setBreakpoints",
            "arguments": {
                "source": {"path": bp_file.to_string_lossy()},
                "breakpoints": [{"line": 3}],
            }
        }),
    );
    let _sbp = dap_recv(&mut reader);
    dap_send(
        &mut stream,
        &serde_json::json!({"seq": 3, "type": "request", "command": "configurationDone"}),
    );

    let mut saw_stopped = false;
    for _ in 0..10 {
        let msg = dap_recv(&mut reader);
        if msg["type"] == "event" && msg["event"] == "stopped" {
            saw_stopped = true;
            break;
        }
    }
    assert!(saw_stopped, "expected DAP stopped event on breakpoint");

    dap_send(
        &mut stream,
        &serde_json::json!({"seq": 4, "type": "request", "command": "continue", "arguments": {"threadId": 1}}),
    );
    let _cont = dap_recv(&mut reader);
    dap_send(
        &mut stream,
        &serde_json::json!({"seq": 5, "type": "request", "command": "disconnect"}),
    );

    let status = guard.0.wait().unwrap();
    assert!(status.success(), "DAP watch exited with {status}");
}

#[test]
fn dev_supervises_command_and_attach_rejects_old_python() {
    let mut repo = TempRepo::new("dev_attach");
    repo.stop_daemon = true;
    repo.write(
        "tests/test_dev.py",
        "def test_ok():\n    assert 1 + 1 == 2\n",
    );

    let py_cmd = if repo.python.contains(' ') {
        format!("\"{}\"", repo.python)
    } else {
        repo.python.clone()
    };
    let dev_out = repo.run(&[
        "dev",
        "--cmd",
        &format!("{py_cmd} -c \"import time; time.sleep(10)\""),
        "--max-cycles",
        "1",
        "--llm",
        "--python",
        &repo.python,
    ]);
    assert!(
        dev_out.status.success(),
        "{}",
        String::from_utf8_lossy(&dev_out.stderr)
    );

    // Fake Python 3.13 shim verifies clear unsupported-version message on <= 3.13.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let shim = repo.path.join("fake_py313.sh");
        fs::write(
            &shim,
            "#!/bin/sh\necho '{\"major\": 3, \"minor\": 13, \"has_remote_exec\": false}'\n",
        )
        .unwrap();
        fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();
        let attach_out = repo.run(&[
            "attach",
            "12345",
            "--probe",
            "stack",
            "--python",
            &shim.to_string_lossy(),
        ]);
        assert_eq!(attach_out.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&attach_out.stderr).contains("Python 3.14+"));
    }
}
