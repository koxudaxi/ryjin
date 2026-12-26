//! Integrated application supervisor (`ryjin dev --cmd`) and live probe attachment
//! (`ryjin attach <pid> --probe <target>`, using Python 3.14+ `PEP 768` `sys.remote_exec`
//! with an authenticated `ryjin dev` loopback fallback when OS policy denies `task_for_pid`).

use crate::daemon;
use crate::watch::{self, WatchOptions};
use anyhow::{Context, Result, bail};
use notify::{Event, RecursiveMode, Watcher};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const ATTACH_SITECUSTOMIZE_PY: &str = r#"
import atexit, hmac, json, os, socket, struct, sys, tempfile, threading
_boot = os.environ.get("RYJIN_ATTACH_BOOT_DIR", "")
if _boot and _boot in sys.path:
    sys.path.remove(_boot)

def _ryjin_start_attach_listener():
    ctrl_dir = os.environ.get("RYJIN_ATTACH_DIR", "")
    token = os.environ.get("RYJIN_ATTACH_TOKEN", "")
    if not ctrl_dir or not token:
        return
    ep_path = os.path.join(ctrl_dir, f"ryjin_attach_{os.getpid()}.json")
    try:
        srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        srv.bind(("127.0.0.1", 0))
        srv.listen(4)
        port = srv.getsockname()[1]
        tmp = ep_path + ".tmp"
        with open(tmp, "w", encoding="utf-8") as f:
            json.dump({"host": "127.0.0.1", "port": port, "token": token, "pid": os.getpid()}, f)
        try:
            os.chmod(tmp, 0o600)
        except OSError:
            pass
        os.replace(tmp, ep_path)
    except OSError:
        return

    def _cleanup():
        try:
            os.unlink(ep_path)
        except OSError:
            pass
        try:
            srv.close()
        except OSError:
            pass

    atexit.register(_cleanup)

    def _serve():
        while True:
            try:
                conn, _ = srv.accept()
            except OSError:
                break
            with conn:
                try:
                    hdr = b""
                    while len(hdr) < 4:
                        ch = conn.recv(4 - len(hdr))
                        if not ch:
                            break
                        hdr += ch
                    if len(hdr) < 4:
                        continue
                    (n,) = struct.unpack("!I", hdr)
                    if n > 4 * 1024 * 1024:
                        continue
                    body = b""
                    while len(body) < n:
                        ch = conn.recv(min(65536, n - len(body)))
                        if not ch:
                            break
                        body += ch
                    req = json.loads(body.decode("utf-8"))
                    if not hmac.compare_digest(str(req.get("auth_token", "")), token):
                        continue
                    script_path = req.get("script_path", "")
                    if script_path and os.path.isfile(script_path):
                        with open(script_path, "r", encoding="utf-8") as sf:
                            code = sf.read()
                        ns = {"__name__": "__ryjin_attach__"}
                        exec(compile(code, script_path, "exec"), ns, ns)
                    resp = json.dumps({"ok": True}).encode("utf-8")
                    conn.sendall(struct.pack("!I", len(resp)) + resp)
                except Exception as exc:
                    try:
                        resp = json.dumps({"ok": False, "error": str(exc)}).encode("utf-8")
                        conn.sendall(struct.pack("!I", len(resp)) + resp)
                    except OSError:
                        pass

    t = threading.Thread(target=_serve, daemon=True, name="ryjin-attach")
    t.start()

_ryjin_start_attach_listener()
"#;

pub fn attach_control_dir() -> Result<PathBuf> {
    let dir = std::env::temp_dir().join(format!("ryjin_attach_{}", daemon::current_scope_tag()));
    daemon::ensure_private_dir(&dir)?;
    Ok(dir)
}

fn is_py_change(root: &Path, path: &Path) -> Option<PathBuf> {
    if path.extension().and_then(|e| e.to_str()) != Some("py") {
        return None;
    }
    let rel = path.strip_prefix(root).ok()?;
    for c in rel.components() {
        let name = c.as_os_str().to_string_lossy();
        if matches!(
            name.as_ref(),
            ".git"
                | ".ryjin_cache"
                | "__pycache__"
                | ".venv"
                | "venv"
                | "target"
                | "site"
                | ".cache"
                | "dist"
        ) {
            return None;
        }
    }
    Some(rel.to_path_buf())
}

pub fn run_dev(
    root: &Path,
    cmd_str: &str,
    python: Option<&Path>,
    workers: usize,
    llm: bool,
    debounce_ms: u64,
    max_cycles: Option<usize>,
) -> Result<()> {
    let ctrl_dir = attach_control_dir()?;
    let boot_dir = ctrl_dir.join(format!("boot_{}", std::process::id()));
    daemon::ensure_private_dir(&boot_dir)?;
    let site_py = boot_dir.join("sitecustomize.py");
    std::fs::write(&site_py, ATTACH_SITECUSTOMIZE_PY)?;
    let attach_token = daemon::generate_secret_token();

    let prev_pypath = std::env::var("PYTHONPATH").unwrap_or_default();
    let sep = if cfg!(windows) { ";" } else { ":" };
    let new_pypath = if prev_pypath.is_empty() {
        boot_dir.to_string_lossy().to_string()
    } else {
        format!("{}{sep}{prev_pypath}", boot_dir.to_string_lossy())
    };

    let mut shell_cmd = if cfg!(windows) {
        let mut c = Command::new("cmd");
        c.args(["/C", cmd_str]);
        c
    } else {
        let mut c = Command::new("sh");
        c.args(["-c", cmd_str]);
        c
    };
    shell_cmd
        .current_dir(root)
        .env("PYTHONPATH", &new_pypath)
        .env("RYJIN_ATTACH_BOOT_DIR", &boot_dir)
        .env("RYJIN_ATTACH_DIR", &ctrl_dir)
        .env("RYJIN_ATTACH_TOKEN", &attach_token)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());

    let mut app_child = shell_cmd
        .spawn()
        .with_context(|| format!("failed to spawn dev command `{cmd_str}`"))?;
    let app_pid = app_child.id();
    if !llm {
        println!("ryjin dev: supervising pid {app_pid} (`{cmd_str}`)");
    }

    let (tx, rx) = mpsc::channel::<notify::Result<Event>>();
    let mut watcher =
        notify::recommended_watcher(tx).context("failed to initialize filesystem watcher")?;
    watcher.watch(root, RecursiveMode::Recursive)?;

    let wopts = WatchOptions {
        paths: Vec::new(),
        keyword: None,
        markexpr: None,
        workers,
        cov: false,
        llm,
        locals: true,
        python: python.map(Path::to_path_buf),
        dap_addr: None,
        break_on_fail: false,
        debounce_ms,
        max_cycles,
    };

    let _ = watch::run_watch_cycle(root, &wopts, &[]);
    let mut cycles = 1usize;
    let debounce = Duration::from_millis(debounce_ms.max(20));
    let mut pending: BTreeSet<PathBuf> = BTreeSet::new();
    let mut last_event: Option<Instant> = None;

    let result = loop {
        if let Some(max) = max_cycles
            && cycles >= max
        {
            daemon::kill_pid(app_child.id());
            let _ = app_child.kill();
            let _ = app_child.wait();
            break Ok(());
        }
        if let Some(status) = app_child.try_wait()? {
            if !llm {
                println!("ryjin dev: app exited with {status}");
            }
            break Ok(());
        }
        match rx.recv_timeout(Duration::from_millis(25)) {
            Ok(Ok(ev)) => {
                for p in ev.paths {
                    if let Some(rel) = is_py_change(root, &p) {
                        pending.insert(rel);
                        last_event = Some(Instant::now());
                    }
                }
            }
            Ok(Err(e)) => eprintln!("ryjin dev: watcher error: {e}"),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break Ok(()),
        }
        if let Some(t) = last_event
            && t.elapsed() >= debounce
            && !pending.is_empty()
        {
            let batch: Vec<PathBuf> = pending.iter().cloned().collect();
            pending.clear();
            last_event = None;
            let _ = watch::run_watch_cycle(root, &wopts, &batch);
            cycles += 1;
        }
    };

    let _ = std::fs::remove_dir_all(&boot_dir);
    let _ = std::fs::remove_file(ctrl_dir.join(format!("ryjin_attach_{app_pid}.json")));
    result
}

fn build_attach_probe_script(
    out_path: &Path,
    probes: &[String],
    vars: &[String],
    max_hits: usize,
) -> String {
    let probes_json = serde_json::to_string(probes).unwrap_or_else(|_| "[]".to_string());
    let vars_json = serde_json::to_string(vars).unwrap_or_else(|_| "[]".to_string());
    let out_json = serde_json::to_string(&out_path.to_string_lossy().to_string())
        .unwrap_or_else(|_| "\"\"".to_string());
    let template = r#"
import asyncio, json, os, re, sys
_OUT = __OUT_JSON__
_PROBES = __PROBES_JSON__
_VARS = set(__VARS_JSON__)
_MAX_HITS = __MAX_HITS__
_SECRET_RE = re.compile(r"(token|secret|password|passwd|pwd|key|auth|credential|bearer)", re.IGNORECASE)

def _safe_repr(val, depth=0):
    if depth >= 2:
        if isinstance(val, dict): return f"{{...({len(val)} items)}}"
        if isinstance(val, (list, tuple, set)): return f"[...({len(val)} items)]"
    if isinstance(val, dict):
        parts = []
        for i, (k, v) in enumerate(val.items()):
            if i >= 12:
                parts.append(f"...(+{len(val) - i})")
                break
            ks = str(k)
            vs = "[REDACTED]" if _SECRET_RE.search(ks) else _safe_repr(v, depth + 1)
            parts.append(f"{ks!r}: {vs}")
        return "{" + ", ".join(parts) + "}"
    try:
        s = repr(val)
    except Exception:
        s = f"<unreprable {type(val).__name__}>"
    return s if len(s) <= 240 else s[:237] + "..."

def _snap_locals(frame):
    res = {}
    for k, v in list(frame.f_locals.items()):
        if k.startswith("__"): continue
        if _VARS and k not in _VARS: continue
        res[k] = {"type": type(v).__name__, "value": "[REDACTED]" if _SECRET_RE.search(k) else _safe_repr(v)}
    return res

def _emit(ev):
    tmp = _OUT + ".tmp"
    existing = ""
    if os.path.exists(_OUT):
        try:
            with open(_OUT, "r", encoding="utf-8") as ef:
                existing = ef.read()
        except OSError:
            pass
    with open(tmp, "w", encoding="utf-8") as f:
        f.write(existing + json.dumps(ev, ensure_ascii=False) + "\n")
    os.replace(tmp, _OUT)

def _dump_live_stacks():
    frames = sys._current_frames()
    threads = []
    for tid, fr in frames.items():
        st = []
        cur = fr
        depth = 0
        while cur is not None and depth < 12:
            st.append(f"{cur.f_code.co_filename}:{cur.f_lineno} in {cur.f_code.co_name}")
            cur = cur.f_back
            depth += 1
        threads.append({"tid": tid, "stack": st, "locals": _snap_locals(fr)})
    atasks = []
    try:
        loop = asyncio.get_running_loop()
        for t in asyncio.all_tasks(loop):
            atasks.append({"name": t.get_name(), "done": t.done(), "coro": str(t.get_coro())})
    except Exception:
        pass
    _emit({"t": "probe", "at": "stack", "fn": "<live>", "pid": os.getpid(), "threads": threads, "asyncio_tasks": atasks})

if not _PROBES or "stack" in _PROBES:
    _dump_live_stacks()
else:
    mon = getattr(sys, "monitoring", None)
    if mon is None:
        _dump_live_stacks()
    else:
        tool_id = 3
        hits = [0]
        targets = []
        for spec in _PROBES:
            if ":" in spec:
                left, right = spec.rsplit(":", 1)
                if right.isdigit():
                    targets.append(("line", os.path.abspath(left), int(right)))
                else:
                    targets.append(("func", left, right))
            else:
                targets.append(("stack", spec, ""))
        bound = []
        for kind, left, right in targets:
            if kind == "func":
                mod = sys.modules.get(left)
                if mod is not None:
                    obj = mod
                    for part in str(right).split("."):
                        obj = getattr(obj, part, None)
                        if obj is None: break
                    code = getattr(obj, "__code__", None)
                    if code is not None:
                        bound.append(("func", code, f"{left}:{right}"))
            elif kind == "line":
                for mod in list(sys.modules.values()):
                    mf = getattr(mod, "__file__", None)
                    if mf and os.path.abspath(mf) == left:
                        for v in list(vars(mod).values()):
                            co = getattr(v, "__code__", None)
                            if co is not None and co.co_firstlineno <= int(right):
                                bound.append(("line", co, f"{left}:{right}"))
        if not bound:
            _dump_live_stacks()
        else:
            try:
                mon.use_tool_id(tool_id, "ryjin_attach_probe")
            except Exception:
                pass
            disable = mon.DISABLE
            def _on_start(code, offset):
                if hits[0] >= _MAX_HITS:
                    mon.set_local_events(tool_id, code, 0)
                    return disable
                hits[0] += 1
                fr = sys._getframe(1)
                st = []
                cur = fr
                while cur is not None and len(st) < 10:
                    st.append(f"{cur.f_code.co_filename}:{cur.f_lineno} in {cur.f_code.co_name}")
                    cur = cur.f_back
                _emit({"t": "probe", "at": f"{code.co_filename}:{code.co_firstlineno}", "fn": code.co_qualname, "stack": st, "locals": _snap_locals(fr)})
                if hits[0] >= _MAX_HITS:
                    mon.set_local_events(tool_id, code, 0)
                    return disable
            def _on_line(code, lineno):
                want = any(k == "line" and co is code and lbl.endswith(f":{lineno}") for k, co, lbl in bound)
                if not want:
                    return disable
                if hits[0] >= _MAX_HITS:
                    mon.set_local_events(tool_id, code, 0)
                    return disable
                hits[0] += 1
                fr = sys._getframe(1)
                _emit({"t": "probe", "at": f"{code.co_filename}:{lineno}", "fn": code.co_qualname, "stack": [f"{code.co_filename}:{lineno} in {code.co_name}"], "locals": _snap_locals(fr)})
                if hits[0] >= _MAX_HITS:
                    mon.set_local_events(tool_id, code, 0)
                    return disable
            mon.register_callback(tool_id, mon.events.PY_START, _on_start)
            mon.register_callback(tool_id, mon.events.LINE, _on_line)
            for kind, code, _ in bound:
                ev = mon.events.PY_START if kind == "func" else mon.events.LINE
                mon.set_local_events(tool_id, code, ev)
"#;
    template
        .replace("__OUT_JSON__", &out_json)
        .replace("__PROBES_JSON__", &probes_json)
        .replace("__VARS_JSON__", &vars_json)
        .replace("__MAX_HITS__", &max_hits.to_string())
}

fn try_attach_socket_fallback(pid: u32, script_path: &Path) -> Result<bool> {
    let ep_path = attach_control_dir()?.join(format!("ryjin_attach_{pid}.json"));
    if !ep_path.is_file() {
        return Ok(false);
    }
    let meta: Value = serde_json::from_str(&std::fs::read_to_string(&ep_path)?)?;
    let host = meta["host"].as_str().unwrap_or("127.0.0.1");
    let port = meta["port"].as_u64().unwrap_or(0) as u16;
    let token = meta["token"].as_str().unwrap_or("");
    let mut stream = TcpStream::connect((host, port))?;
    let body = serde_json::to_vec(&json!({
        "auth_token": token,
        "script_path": script_path.to_string_lossy(),
    }))?;
    stream.write_all(&(body.len() as u32).to_be_bytes())?;
    stream.write_all(&body)?;
    stream.flush()?;
    let mut hdr = [0u8; 4];
    stream.read_exact(&mut hdr)?;
    let len = u32::from_be_bytes(hdr) as usize;
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf)?;
    let resp: Value = serde_json::from_slice(&buf)?;
    Ok(resp["ok"].as_bool().unwrap_or(false))
}

pub fn run_attach(
    pid: u32,
    probes: &[String],
    vars: &[String],
    max_hits: usize,
    timeout_sec: f64,
    python: Option<&Path>,
    root: &Path,
) -> Result<i32> {
    let py = daemon::resolve_python(root, python);

    // Check Python version and PEP 768 (`sys.remote_exec`) availability.
    let mut probe_cmd = Command::new(&py);
    daemon::configure_python_child_env(&mut probe_cmd, &py);
    let probe_ver = probe_cmd
        .args([
            "-c",
            "import json, sys; print(json.dumps({'major': sys.version_info[0], 'minor': sys.version_info[1], 'has_remote_exec': hasattr(sys, 'remote_exec')}))",
        ])
        .output()
        .with_context(|| format!("failed to query Python interpreter {}", py.display()))?;
    if !probe_ver.status.success() {
        bail!("failed to inspect Python interpreter {}", py.display());
    }
    let ver_info: Value = serde_json::from_slice(&probe_ver.stdout)?;
    let major = ver_info["major"].as_u64().unwrap_or(0);
    let minor = ver_info["minor"].as_u64().unwrap_or(0);
    let has_remote_exec = ver_info["has_remote_exec"].as_bool().unwrap_or(false);
    if (major, minor) < (3, 14) || !has_remote_exec {
        eprintln!(
            "ryjin attach: PEP 768 (`sys.remote_exec`) requires Python 3.14+; detected Python {major}.{minor}."
        );
        return Ok(2);
    }

    let run_dir = std::env::temp_dir().join(format!(
        "ryjin_probe_attach_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    daemon::ensure_private_dir(&run_dir)?;
    let script_path = run_dir.join("probe.py");
    let out_path = run_dir.join("probe.jsonl");
    std::fs::write(
        &script_path,
        build_attach_probe_script(&out_path, probes, vars, max_hits),
    )?;

    let mut exec_cmd = Command::new(&py);
    daemon::configure_python_child_env(&mut exec_cmd, &py);
    let exec_out = exec_cmd
        .args([
            "-c",
            "import sys; sys.remote_exec(int(sys.argv[1]), sys.argv[2])",
            &pid.to_string(),
            &script_path.to_string_lossy(),
        ])
        .output()?;

    let mut delivered = exec_out.status.success();
    if !delivered {
        let stderr = String::from_utf8_lossy(&exec_out.stderr);
        if stderr.contains("PermissionError") || stderr.contains("task port") {
            delivered = try_attach_socket_fallback(pid, &script_path).unwrap_or(false);
            if !delivered {
                let _ = std::fs::remove_dir_all(&run_dir);
                eprintln!(
                    "ryjin attach: OS denied task port access for PID {pid} ({}). Start the target via `ryjin dev --cmd ...` or run with elevated permissions.",
                    stderr.trim()
                );
                return Ok(2);
            }
        } else {
            let _ = std::fs::remove_dir_all(&run_dir);
            eprintln!(
                "ryjin attach: sys.remote_exec failed for PID {pid}: {}",
                stderr.trim()
            );
            return Ok(1);
        }
    }

    let deadline = Instant::now() + Duration::from_secs_f64(timeout_sec.max(0.2));
    while Instant::now() < deadline {
        if out_path.is_file() {
            let content = std::fs::read_to_string(&out_path)?;
            if !content.trim().is_empty() {
                print!("{content}");
                let _ = std::fs::remove_dir_all(&run_dir);
                return Ok(0);
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }

    let _ = std::fs::remove_dir_all(&run_dir);
    eprintln!("ryjin attach: timed out waiting for probe hit on PID {pid} after {timeout_sec:.1}s");
    Ok(1)
}
