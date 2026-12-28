//! Cross-OS client and lifecycle supervisor for the persistent daemon host
//! (Unix domain socket on Linux/macOS, authenticated loopback TCP on Windows and when
//! `RYJIN_DAEMON_TRANSPORT=tcp`), cold runner, hard timeout reaping, and pytest passthrough.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

#[path = "daemon_mgmt.rs"]
pub mod daemon_mgmt;

pub const ZYGOTE_HOST_PY: &str = include_str!("zygote_host.py");
pub const RYJIN_INIT_PY: &str = include_str!("../../../python/ryjin/__init__.py");
pub const RYJIN_MAIN_PY: &str = include_str!("../../../python/ryjin/__main__.py");
pub const RYJIN_SNAPSHOT_PY: &str = include_str!("../../../python/ryjin/snapshot.py");
pub const RYJIN_PYDANTIC_AI_PY: &str = include_str!("../../../python/ryjin/pydantic_ai.py");
pub const RYJIN_PASSTHROUGH_LLM_PY: &str =
    include_str!("../../../python/ryjin/_passthrough_llm.py");
pub const RYJIN_SUBPROC_ZYGOTE_PY: &str = include_str!("../../../python/ryjin/_subproc_zygote.py");
pub const RYJIN_REPLAY_CAPSULE_PY: &str = include_str!("../../../python/ryjin/_replay_capsule.py");
const MAX_RPC_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonEndpoint {
    #[cfg(unix)]
    UnixSocket(PathBuf),
    LoopbackTcp {
        endpoint_file: PathBuf,
    },
}

impl DaemonEndpoint {
    pub fn display_path(&self) -> &Path {
        match self {
            #[cfg(unix)]
            Self::UnixSocket(p) => p.as_path(),
            Self::LoopbackTcp { endpoint_file } => endpoint_file.as_path(),
        }
    }

    pub fn exists(&self) -> bool {
        self.display_path().exists()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TcpEndpointMeta {
    host: String,
    port: u16,
    token: String,
    pid: u32,
}

pub fn ensure_private_dir(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

pub fn current_scope_tag() -> String {
    let mut h = blake3::Hasher::new();
    for key in ["USER", "LOGNAME", "USERNAME"] {
        if let Ok(v) = std::env::var(key) {
            h.update(v.as_bytes());
            h.update(b"\0");
        }
    }
    h.update(std::env::temp_dir().to_string_lossy().as_bytes());
    h.finalize().to_hex()[..10].to_string()
}

pub fn use_tcp_transport() -> bool {
    if cfg!(not(unix)) {
        return true;
    }
    std::env::var("RYJIN_DAEMON_TRANSPORT")
        .map(|v| v.eq_ignore_ascii_case("tcp"))
        .unwrap_or(false)
}

fn has_path_component(p: &Path) -> bool {
    p.is_absolute() || p.parent().is_some_and(|par| !par.as_os_str().is_empty())
}

pub fn is_pre_commit_env_path(path: &Path) -> bool {
    path.components().any(|c| {
        c.as_os_str()
            .to_str()
            .is_some_and(|s| s.eq_ignore_ascii_case("pre-commit"))
    })
}

fn venv_root_from_python(python: &Path) -> Option<PathBuf> {
    if !has_path_component(python) {
        return None;
    }
    let bin_dir = python.parent()?;
    let venv_dir = bin_dir.parent()?;
    venv_dir
        .join("pyvenv.cfg")
        .is_file()
        .then(|| venv_dir.to_path_buf())
}

fn path_without_pre_commit() -> Option<std::ffi::OsString> {
    let raw = std::env::var_os("PATH")?;
    let kept: Vec<PathBuf> = std::env::split_paths(&raw)
        .filter(|dir| !is_pre_commit_env_path(dir))
        .collect();
    std::env::join_paths(kept).ok()
}

fn is_executable_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).is_ok_and(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

fn find_exe_in_path(name: &Path, skip_pre_commit: bool) -> Option<PathBuf> {
    let raw_path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&raw_path) {
        if skip_pre_commit && is_pre_commit_env_path(&dir) {
            continue;
        }
        let cand = dir.join(name);
        if is_executable_file(&cand) {
            return Some(std::path::absolute(&cand).unwrap_or(cand));
        }
        #[cfg(windows)]
        if cand.extension().is_none() {
            let exe = dir.join(format!("{}.exe", name.to_string_lossy()));
            if is_executable_file(&exe) {
                return Some(std::path::absolute(&exe).unwrap_or(exe));
            }
        }
    }
    None
}

fn venv_candidates(base: &Path) -> Vec<PathBuf> {
    #[cfg(windows)]
    {
        vec![
            base.join(".venv").join("Scripts").join("python.exe"),
            base.join(".venv-314t").join("Scripts").join("python.exe"),
            base.join("venv").join("Scripts").join("python.exe"),
        ]
    }
    #[cfg(not(windows))]
    {
        vec![
            base.join(".venv/bin/python"),
            base.join(".venv-314t/bin/python"),
            base.join("venv/bin/python"),
            base.join(".venv/bin/python3"),
            base.join("venv/bin/python3"),
        ]
    }
}

fn has_uv_workspace_table(pyproject_toml: &str) -> bool {
    toml::from_str::<toml::Value>(pyproject_toml)
        .ok()
        .and_then(|doc| {
            doc.get("tool")
                .and_then(|t| t.get("uv"))
                .and_then(|u| u.get("workspace"))
                .and_then(toml::Value::as_table)
                .map(|_| true)
        })
        .unwrap_or(false)
}

pub fn resolve_python_with_source(root: &Path, explicit: Option<&Path>) -> (PathBuf, &'static str) {
    resolve_python_with_source_inner(root, explicit, std::env::var_os("VIRTUAL_ENV"), None)
}

pub(crate) fn resolve_python_with_source_inner(
    root: &Path,
    explicit: Option<&Path>,
    virtual_env: Option<std::ffi::OsString>,
    exe_override: Option<&Path>,
) -> (PathBuf, &'static str) {
    // CRITICAL: Never `canonicalize()` a `.venv/bin/python` symlink! CPython locates `../pyvenv.cfg`
    // relative to the un-dereferenced symlink path in `argv[0]`. Use `std::path::absolute` instead,
    // leaving bare executable names untouched for PATH lookup (checked before child env scrubbing
    // in `configure_python_child_env`).
    if let Some(p) = explicit {
        let resolved = if has_path_component(p) {
            std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf())
        } else {
            p.to_path_buf()
        };
        return (resolved, "--python");
    }
    let venv_env = virtual_env.map(PathBuf::from);
    let venv_is_pre_commit = venv_env.as_deref().is_some_and(is_pre_commit_env_path);
    let venv_py_cand = venv_env
        .as_deref()
        .filter(|_| !venv_is_pre_commit)
        .map(|venv| {
            if cfg!(windows) {
                venv.join("Scripts").join("python.exe")
            } else {
                venv.join("bin").join("python")
            }
        })
        .filter(|cand| is_executable_file(cand));
    let exe_venv_py = daemon_mgmt::exe_colocated_venv_python(exe_override);
    let exe_venv_dir = exe_venv_py
        .as_deref()
        .and_then(Path::parent)
        .and_then(Path::parent);
    if let (Some(venv), Some(cand)) = (venv_env.as_deref(), venv_py_cand.as_deref()) {
        let abs_venv = std::path::absolute(venv).unwrap_or_else(|_| venv.to_path_buf());
        let abs_root = std::path::absolute(root).unwrap_or_else(|_| root.to_path_buf());
        // Canonicalize only for containment/equality checks; never dereference the returned symlink.
        let inside_root = abs_venv.starts_with(&abs_root)
            || std::fs::canonicalize(venv)
                .ok()
                .zip(std::fs::canonicalize(root).ok())
                .is_some_and(|(cv, cr)| cv.starts_with(&cr));
        let venv_bin_abs = cand.parent().and_then(|p| std::path::absolute(p).ok());
        let path_first_matches = std::env::var_os("PATH").is_some_and(|raw| {
            let py_names: &[&str] = if cfg!(windows) {
                &["python.exe", "python3.exe"]
            } else {
                &["python", "python3"]
            };
            std::env::split_paths(&raw)
                .find(|dir| py_names.iter().any(|n| is_executable_file(&dir.join(n))))
                .and_then(|dir| std::path::absolute(&dir).ok())
                .zip(venv_bin_abs.as_deref())
                .is_some_and(|(first_dir, vb)| daemon_mgmt::dirs_match_canonical(&first_dir, vb))
        });
        let matches_exe_venv =
            exe_venv_dir.is_some_and(|ed| daemon_mgmt::dirs_match_canonical(&abs_venv, ed));
        if inside_root || path_first_matches || matches_exe_venv {
            return (
                std::path::absolute(cand).unwrap_or_else(|_| cand.to_path_buf()),
                "VIRTUAL_ENV",
            );
        }
    }
    if let Some(co_py) = exe_venv_py.as_ref()
        && exe_venv_dir.is_some_and(daemon_mgmt::venv_has_pytest_installed)
    {
        return (co_py.clone(), "exe-venv");
    }
    for cand in venv_candidates(root) {
        if is_executable_file(&cand) {
            return (std::path::absolute(&cand).unwrap_or(cand), ".venv");
        }
    }

    if let Some(cand) = venv_py_cand {
        return (std::path::absolute(&cand).unwrap_or(cand), "VIRTUAL_ENV");
    }

    // Only walk ancestors up to an enclosing `[tool.uv.workspace]` root.
    for ancestor in root.ancestors().skip(1) {
        let pyproject = ancestor.join("pyproject.toml");
        if pyproject.is_file()
            && std::fs::read_to_string(&pyproject).is_ok_and(|txt| has_uv_workspace_table(&txt))
        {
            for cand in venv_candidates(ancestor) {
                if is_executable_file(&cand) {
                    return (std::path::absolute(&cand).unwrap_or(cand), "workspace");
                }
            }
            break;
        }
    }

    if let Some(co_py) = exe_venv_py {
        return (co_py, "exe-venv");
    }

    let path_has_pre_commit = std::env::var_os("PATH")
        .is_some_and(|raw| std::env::split_paths(&raw).any(|d| is_pre_commit_env_path(&d)));
    if venv_is_pre_commit || path_has_pre_commit {
        #[cfg(windows)]
        let names = ["python.exe", "python3.exe"];
        #[cfg(not(windows))]
        let names = ["python3", "python"];
        for name in names {
            if let Some(found) = find_exe_in_path(Path::new(name), true) {
                return (found, "PATH");
            }
        }
    }

    (
        PathBuf::from(if cfg!(windows) { "python" } else { "python3" }),
        "PATH",
    )
}

pub fn resolve_python(root: &Path, explicit: Option<&Path>) -> PathBuf {
    resolve_python_with_source(root, explicit).0
}

fn daemon_hash(root: &Path, python: Option<&Path>) -> String {
    let canonical_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let resolved_py = resolve_python(root, python);
    let mut hasher = blake3::Hasher::new();
    hasher.update(canonical_root.to_string_lossy().as_bytes());
    hasher.update(b"\0");
    hasher.update(resolved_py.to_string_lossy().as_bytes());
    hasher.finalize().to_hex()[..12].to_string()
}

pub fn socket_path_for(root: &Path, python: Option<&Path>) -> PathBuf {
    let hash = daemon_hash(root, python);
    std::env::temp_dir().join(format!("ryjin_{hash}.sock"))
}

pub fn endpoint_for(root: &Path, python: Option<&Path>) -> DaemonEndpoint {
    if use_tcp_transport() {
        let hash = daemon_hash(root, python);
        DaemonEndpoint::LoopbackTcp {
            endpoint_file: std::env::temp_dir().join(format!("ryjin_{hash}.endpoint.json")),
        }
    } else {
        #[cfg(unix)]
        {
            DaemonEndpoint::UnixSocket(socket_path_for(root, python))
        }
        #[cfg(not(unix))]
        {
            let hash = daemon_hash(root, python);
            DaemonEndpoint::LoopbackTcp {
                endpoint_file: std::env::temp_dir().join(format!("ryjin_{hash}.endpoint.json")),
            }
        }
    }
}

pub fn generate_secret_token() -> String {
    let mut h = blake3::Hasher::new();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    h.update(&nanos.to_le_bytes());
    h.update(&std::process::id().to_le_bytes());
    for var in ["RYJIN_TEST_NONCE", "USER", "HOME", "PATH"] {
        if let Ok(v) = std::env::var(var) {
            h.update(v.as_bytes());
        }
    }
    let stack_addr = &nanos as *const u128 as usize;
    h.update(&stack_addr.to_le_bytes());
    h.finalize().to_hex().to_string()
}

fn write_file_if_changed(dir: &Path, path: &Path, contents: &str) -> Result<()> {
    let expected = blake3::hash(contents.as_bytes());
    let need_write = match std::fs::read(path) {
        Ok(existing) => blake3::hash(&existing) != expected,
        Err(_) => true,
    };
    if need_write {
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("module.py");
        let tmp = dir.join(format!("{name}.{}.tmp", std::process::id()));
        std::fs::write(&tmp, contents)?;
        std::fs::rename(&tmp, path)?;
    }
    Ok(())
}

pub fn script_path() -> Result<PathBuf> {
    let mut hasher = blake3::Hasher::new();
    for part in [
        ZYGOTE_HOST_PY,
        RYJIN_INIT_PY,
        RYJIN_MAIN_PY,
        RYJIN_SNAPSHOT_PY,
        RYJIN_PYDANTIC_AI_PY,
        RYJIN_PASSTHROUGH_LLM_PY,
        RYJIN_SUBPROC_ZYGOTE_PY,
        RYJIN_REPLAY_CAPSULE_PY,
    ] {
        hasher.update(part.as_bytes());
        hasher.update(b"\0");
    }
    let code_hex = hasher.finalize().to_hex();
    let scope = current_scope_tag();
    let dir = std::env::temp_dir().join(format!("ryjin_host_{scope}_{}", &code_hex[..10]));
    ensure_private_dir(&dir)?;
    // Keep `zygote_host.py` and the companion `ryjin` package side by side so workers can
    // import both inside isolated sub-interpreters and standalone binary runs.
    let pkg_dir = dir.join("ryjin");
    ensure_private_dir(&pkg_dir)?;
    let p = dir.join("zygote_host.py");
    write_file_if_changed(&dir, &p, ZYGOTE_HOST_PY)?;
    write_file_if_changed(&pkg_dir, &pkg_dir.join("__init__.py"), RYJIN_INIT_PY)?;
    write_file_if_changed(&pkg_dir, &pkg_dir.join("__main__.py"), RYJIN_MAIN_PY)?;
    write_file_if_changed(&pkg_dir, &pkg_dir.join("snapshot.py"), RYJIN_SNAPSHOT_PY)?;
    write_file_if_changed(
        &pkg_dir,
        &pkg_dir.join("pydantic_ai.py"),
        RYJIN_PYDANTIC_AI_PY,
    )?;
    write_file_if_changed(
        &pkg_dir,
        &pkg_dir.join("_passthrough_llm.py"),
        RYJIN_PASSTHROUGH_LLM_PY,
    )?;
    write_file_if_changed(
        &pkg_dir,
        &pkg_dir.join("_subproc_zygote.py"),
        RYJIN_SUBPROC_ZYGOTE_PY,
    )?;
    write_file_if_changed(
        &pkg_dir,
        &pkg_dir.join("_replay_capsule.py"),
        RYJIN_REPLAY_CAPSULE_PY,
    )?;
    Ok(p)
}

fn exchange_framed_streaming<S: Read + Write, F: FnMut(&Value)>(
    stream: &mut S,
    payload: &Value,
    on_progress: &mut F,
) -> Result<Value> {
    let raw = serde_json::to_vec(payload)?;
    if raw.len() > MAX_RPC_BYTES {
        bail!("RPC request exceeds {MAX_RPC_BYTES} bytes ({})", raw.len());
    }
    let len_hdr = (raw.len() as u32).to_be_bytes();
    stream.write_all(&len_hdr)?;
    stream.write_all(&raw)?;
    stream.flush()?;

    loop {
        let mut resp_hdr = [0u8; 4];
        stream.read_exact(&mut resp_hdr)?;
        let resp_len = u32::from_be_bytes(resp_hdr) as usize;
        if resp_len > MAX_RPC_BYTES {
            bail!("RPC response exceeds {MAX_RPC_BYTES} bytes ({resp_len})");
        }
        let mut buf = vec![0u8; resp_len];
        stream.read_exact(&mut buf)?;
        let msg: Value = serde_json::from_slice(&buf)?;
        if msg.get("stream").and_then(Value::as_str) == Some("progress") {
            on_progress(&msg);
            continue;
        }
        return Ok(msg);
    }
}

pub(crate) fn synthesize_timeout_response(timeout_sec: f64) -> Value {
    json!({
        "ok": true,
        "timed_out": true,
        "backend_used": "timeout-reaped",
        "workers_used": 1,
        "passed": 0,
        "failed": 1,
        "skipped": 0,
        "failures": [{
            "node_id": "<timeout>",
            "duration_ms": (timeout_sec * 1000.0).round(),
            "stage": "call",
            "exc_type": "TimeoutError",
            "hit_project_code": false,
            "longrepr": format!("Execution exceeded hard wall-clock timeout ({timeout_sec:.2}s); hung workers were terminated."),
            "locals": null,
        }],
        "probes": [],
        "cov_files_hit": 0,
        "cov_lines_hit": 0,
        "cov_file_lines": {},
        "dyn_reach": {},
        "direct_cases": 0,
        "plan_cache_hit": false,
    })
}

pub fn kill_pid(pid: u32) {
    #[cfg(unix)]
    {
        let _ = Command::new("kill")
            .args(["-KILL", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/F", "/T"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

fn terminate_child_gracefully(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        let _ = Command::new("kill")
            .args(["-TERM", &child.id().to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let grace = Instant::now() + Duration::from_millis(250);
        while Instant::now() < grace {
            if child.try_wait().ok().flatten().is_some() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    kill_pid(child.id());
    let _ = child.kill();
    let _ = child.wait();
}

pub fn send_rpc_endpoint_streaming<F: FnMut(&Value)>(
    endpoint: &DaemonEndpoint,
    payload: &Value,
    timeout_sec: Option<f64>,
    on_progress: &mut F,
) -> Result<Value> {
    let is_ctrl = matches!(payload["cmd"].as_str(), Some("status" | "stop"));
    let io_timeout = match timeout_sec {
        Some(s) => Some(Duration::from_secs_f64((s + 3.0).max(1.0))),
        None if is_ctrl => Some(Duration::from_secs(5)),
        None => None,
    };
    match endpoint {
        #[cfg(unix)]
        DaemonEndpoint::UnixSocket(sock_path) => {
            let mut stream = UnixStream::connect(sock_path).with_context(|| {
                format!("failed to connect to daemon socket {}", sock_path.display())
            })?;
            stream.set_read_timeout(io_timeout)?;
            stream.set_write_timeout(io_timeout)?;
            match exchange_framed_streaming(&mut stream, payload, on_progress) {
                Ok(v) => Ok(v),
                Err(err) => {
                    if let Some(secs) = timeout_sec
                        && err.downcast_ref::<std::io::Error>().is_some_and(|e| {
                            matches!(
                                e.kind(),
                                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                            )
                        })
                    {
                        let _ = std::fs::remove_file(sock_path);
                        return Ok(synthesize_timeout_response(secs));
                    }
                    Err(err)
                }
            }
        }
        DaemonEndpoint::LoopbackTcp { endpoint_file } => {
            let raw_meta = std::fs::read_to_string(endpoint_file).with_context(|| {
                format!(
                    "failed to read TCP daemon endpoint {}",
                    endpoint_file.display()
                )
            })?;
            let meta: TcpEndpointMeta = serde_json::from_str(&raw_meta)?;
            let mut stream =
                TcpStream::connect((meta.host.as_str(), meta.port)).with_context(|| {
                    format!(
                        "failed to connect to TCP daemon {}:{}",
                        meta.host, meta.port
                    )
                })?;
            stream.set_read_timeout(io_timeout)?;
            stream.set_write_timeout(io_timeout)?;
            let mut authed = payload.clone();
            if let Some(obj) = authed.as_object_mut() {
                obj.insert("auth_token".to_string(), Value::String(meta.token));
            }
            match exchange_framed_streaming(&mut stream, &authed, on_progress) {
                Ok(v) => Ok(v),
                Err(err) => {
                    if let Some(secs) = timeout_sec
                        && err.downcast_ref::<std::io::Error>().is_some_and(|e| {
                            matches!(
                                e.kind(),
                                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                            )
                        })
                    {
                        kill_pid(meta.pid);
                        let _ = std::fs::remove_file(endpoint_file);
                        return Ok(synthesize_timeout_response(secs));
                    }
                    Err(err)
                }
            }
        }
    }
}

pub fn collect_caller_env() -> serde_json::Map<String, Value> {
    let mut env_map = serde_json::Map::new();
    for (k, v) in std::env::vars() {
        if matches!(k.as_str(), "SHLVL" | "_" | "OLDPWD") {
            continue;
        }
        env_map.insert(k, Value::String(v));
    }
    env_map
}

fn attach_caller_env(payload: &Value) -> Value {
    let mut out = payload.clone();
    if out["cmd"].as_str() == Some("run")
        && let Some(obj) = out.as_object_mut()
        && !obj.contains_key("caller_env")
    {
        obj.insert(
            "caller_env".to_string(),
            Value::Object(collect_caller_env()),
        );
    }
    out
}

pub fn send_rpc_with_restart<F: FnMut(&Value)>(
    root: &Path,
    python: Option<&Path>,
    payload: &Value,
    timeout_sec: Option<f64>,
    on_progress: &mut F,
) -> Result<Value> {
    let deadline = timeout_sec.map(|s| Instant::now() + Duration::from_secs_f64(s.max(0.0)));
    let rem_budget = |dl: Option<Instant>| -> Option<Duration> {
        dl.map(|d| d.saturating_duration_since(Instant::now()))
    };
    let startup_budget_1 = rem_budget(deadline);
    if startup_budget_1.is_some_and(|d| d.is_zero()) {
        return Ok(synthesize_timeout_response(timeout_sec.unwrap_or(0.0)));
    }
    let (ep, _, _) = ensure_daemon_with_timeout(root, python, startup_budget_1)?;
    let mut req1 = attach_caller_env(payload);
    let rem_rpc_1 = if let Some(dl) = deadline {
        let rem = dl.saturating_duration_since(Instant::now()).as_secs_f64();
        if rem <= 0.0 {
            return Ok(synthesize_timeout_response(timeout_sec.unwrap_or(0.0)));
        }
        req1["timeout_sec"] = json!(rem);
        Some(rem)
    } else {
        None
    };
    let first = send_rpc_endpoint_streaming(&ep, &req1, rem_rpc_1, on_progress);
    if let Ok(ref v) = first
        && v["restart_daemon"].as_bool() == Some(true)
    {
        let startup_budget_2 = rem_budget(deadline);
        if startup_budget_2.is_some_and(|d| d.is_zero()) {
            return Ok(synthesize_timeout_response(timeout_sec.unwrap_or(0.0)));
        }
        let (ep2, _, _) = ensure_daemon_with_timeout(root, python, startup_budget_2)?;
        let (rem_timeout, retry_payload) = if let Some(dl) = deadline {
            let rem = dl.saturating_duration_since(Instant::now()).as_secs_f64();
            if rem <= 0.0 {
                return Ok(synthesize_timeout_response(timeout_sec.unwrap_or(0.0)));
            }
            let mut p = req1;
            p["timeout_sec"] = json!(rem);
            (Some(rem), p)
        } else {
            (None, req1)
        };
        return send_rpc_endpoint_streaming(&ep2, &retry_payload, rem_timeout, on_progress);
    }
    first
}

pub fn send_rpc_endpoint(
    endpoint: &DaemonEndpoint,
    payload: &Value,
    timeout_sec: Option<f64>,
) -> Result<Value> {
    send_rpc_endpoint_streaming(endpoint, payload, timeout_sec, &mut |_| {})
}

#[cfg(unix)]
pub fn send_rpc(sock_path: &Path, payload: &Value) -> Result<Value> {
    send_rpc_endpoint(
        &DaemonEndpoint::UnixSocket(sock_path.to_path_buf()),
        payload,
        None,
    )
}

pub fn run_cold_once(root: &Path, python: Option<&Path>, payload: &Value) -> Result<Value> {
    run_cold_once_with_timeout(root, python, payload, None)
}

pub(crate) fn apply_macos_fork_safety_env(cmd: &mut Command) {
    #[cfg(target_os = "macos")]
    if std::env::var_os("OBJC_DISABLE_INITIALIZE_FORK_SAFETY").is_none() {
        // Why: `libobjc` reads this flag in its `dyld` initializer before `main()`. If any
        // library imported during collection initializes CoreFoundation/Objective-C state
        // (e.g., `_scproxy` via `httpx` or OpenTelemetry), forked workers on macOS abort with
        // `SIGABRT` unless fork-safety enforcement was disabled at interpreter launch.
        cmd.env("OBJC_DISABLE_INITIALIZE_FORK_SAFETY", "YES");
    }
    #[cfg(not(target_os = "macos"))]
    let _ = cmd;
}

pub(crate) fn configure_python_child_env(cmd: &mut Command, resolved_py: &Path) {
    apply_macos_fork_safety_env(cmd);
    let venv_is_pre_commit =
        std::env::var_os("VIRTUAL_ENV").is_some_and(|v| is_pre_commit_env_path(Path::new(&v)));
    let path_has_pre_commit = std::env::var_os("PATH")
        .is_some_and(|raw| std::env::split_paths(&raw).any(|d| is_pre_commit_env_path(&d)));
    if !venv_is_pre_commit && !path_has_pre_commit {
        return;
    }
    let scrubbed_dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|raw| {
            std::env::split_paths(&raw)
                .filter(|d| !is_pre_commit_env_path(d))
                .collect()
        })
        .unwrap_or_default();
    if let Some(venv_dir) = venv_root_from_python(resolved_py) {
        cmd.env("VIRTUAL_ENV", &venv_dir);
        let mut next_path = Vec::with_capacity(scrubbed_dirs.len() + 1);
        if let Some(bin_dir) = resolved_py.parent() {
            next_path.push(bin_dir.to_path_buf());
        }
        next_path.extend(scrubbed_dirs);
        if let Ok(joined) = std::env::join_paths(next_path) {
            cmd.env("PATH", joined);
        }
    } else {
        let bare_in_pre_commit = !has_path_component(resolved_py)
            && find_exe_in_path(resolved_py, false).is_some_and(|p| is_pre_commit_env_path(&p));
        if venv_is_pre_commit && !bare_in_pre_commit {
            cmd.env_remove("VIRTUAL_ENV");
        }
        if !bare_in_pre_commit && let Some(joined) = path_without_pre_commit() {
            cmd.env("PATH", joined);
        }
    }
}

pub fn run_cold_once_streaming<F: FnMut(&Value)>(
    root: &Path,
    python: Option<&Path>,
    payload: &Value,
    timeout_sec: Option<f64>,
    on_progress: &mut F,
) -> Result<Value> {
    let py = resolve_python(root, python);
    let script = script_path()?;
    let req_bytes = serde_json::to_vec(payload)?;
    let want_stream = payload["stream_progress"].as_bool() == Some(true);
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let run_dir = std::env::temp_dir().join(format!("ryjin_cold_{pid}_{nanos}"));
    ensure_private_dir(&run_dir)?;
    let resp_path = run_dir.join("resp.json");
    let stderr_path = run_dir.join("stderr.log");

    let result = (|| -> Result<Value> {
        let mut cmd = Command::new(&py);
        configure_python_child_env(&mut cmd, &py);
        cmd.env("RYJIN_RUST_SUPERVISOR", "1");
        #[cfg(unix)]
        let stderr_cfg = {
            cmd.env("RYJIN_COLD_LIFELINE", "1");
            Stdio::inherit()
        };
        #[cfg(not(unix))]
        let stderr_cfg = Stdio::from(std::fs::File::create(&stderr_path)?);
        let mut child = cmd
            .arg(&script)
            .arg("--cold")
            .arg(root)
            .arg(&resp_path)
            .stdin(Stdio::piped())
            .stdout(if want_stream {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stderr(stderr_cfg)
            .spawn()
            .with_context(|| format!("failed to spawn cold runner with {}", py.display()))?;

        // Keep stdin open on Unix as a parent-death lifeline so the cold host detects
        // external SIGTERM/SIGKILL on `ryjin`, reports in-flight tests, and cleans temp dirs.
        let mut _stdin_lifeline = child.stdin.take();
        if let Some(ref mut stdin) = _stdin_lifeline {
            stdin.write_all(&req_bytes)?;
            stdin.write_all(b"\n")?;
            stdin.flush()?;
        }
        #[cfg(not(unix))]
        drop(_stdin_lifeline);

        let status = if want_stream && let Some(stdout) = child.stdout.take() {
            let (tx, rx) = mpsc::channel::<Value>();
            let reader_handle = std::thread::spawn(move || {
                for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                    if let Ok(msg) = serde_json::from_str::<Value>(&line)
                        && msg.get("stream").and_then(Value::as_str) == Some("progress")
                        && tx.send(msg).is_err()
                    {
                        break;
                    }
                }
            });
            let deadline = timeout_sec
                .map(|secs| Instant::now() + Duration::from_secs_f64((secs + 3.0).max(1.0)));
            let st = loop {
                while let Ok(ev) = rx.try_recv() {
                    on_progress(&ev);
                }
                if let Some(st) = child.try_wait()? {
                    break st;
                }
                if let Some(dl) = deadline
                    && Instant::now() >= dl
                {
                    terminate_child_gracefully(&mut child);
                    drop(rx);
                    return Ok(synthesize_timeout_response(timeout_sec.unwrap_or(0.0)));
                }
                if let Ok(ev) = rx.recv_timeout(Duration::from_millis(15)) {
                    on_progress(&ev);
                }
            };
            // Drain any final progress lines flushed just before process exit without hanging if a grandchild kept stdout open.
            let drain_deadline = Instant::now() + Duration::from_secs(2);
            while !reader_handle.is_finished() && Instant::now() < drain_deadline {
                match rx.recv_timeout(Duration::from_millis(15)) {
                    Ok(ev) => on_progress(&ev),
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
            }
            while let Ok(ev) = rx.try_recv() {
                on_progress(&ev);
            }
            if reader_handle.is_finished() {
                let _ = reader_handle.join();
            }
            st
        } else if let Some(secs) = timeout_sec {
            let deadline = Instant::now() + Duration::from_secs_f64((secs + 3.0).max(1.0));
            loop {
                if let Some(st) = child.try_wait()? {
                    break st;
                }
                if Instant::now() >= deadline {
                    terminate_child_gracefully(&mut child);
                    return Ok(synthesize_timeout_response(secs));
                }
                std::thread::sleep(Duration::from_millis(15));
            }
        } else {
            child.wait()?
        };

        if resp_path.exists() {
            let bytes = std::fs::read(&resp_path)?;
            return Ok(serde_json::from_slice(&bytes)?);
        }
        let stderr_buf = std::fs::read(&stderr_path).unwrap_or_default();
        let tail = if stderr_buf.len() > 8192 {
            &stderr_buf[stderr_buf.len() - 8192..]
        } else {
            &stderr_buf[..]
        };
        let stderr_str = String::from_utf8_lossy(tail);
        if stderr_str.is_empty() {
            bail!("Cold runner exited with status {status} without response");
        }
        bail!("Cold runner exited with status {status} without response: {stderr_str}");
    })();
    let _ = std::fs::remove_dir_all(&run_dir);
    result
}

pub fn run_cold_once_with_timeout(
    root: &Path,
    python: Option<&Path>,
    payload: &Value,
    timeout_sec: Option<f64>,
) -> Result<Value> {
    run_cold_once_streaming(root, python, payload, timeout_sec, &mut |_| {})
}

pub fn ensure_daemon(
    root: &Path,
    python: Option<&Path>,
) -> Result<(DaemonEndpoint, bool, Option<Value>)> {
    ensure_daemon_with_timeout(root, python, None)
}

pub fn ensure_daemon_with_timeout(
    root: &Path,
    python: Option<&Path>,
    startup_budget: Option<Duration>,
) -> Result<(DaemonEndpoint, bool, Option<Value>)> {
    let ep = endpoint_for(root, python);
    if ep.exists()
        && let Ok(status) = send_rpc_endpoint(&ep, &json!({"cmd": "status"}), None)
    {
        return Ok((ep, false, Some(status)));
    }
    let _ = std::fs::remove_file(ep.display_path());
    crate::prefetch::unlink_subsecond_stale_pycs(root);
    let py = resolve_python(root, python);
    let script = script_path()?;

    let mut cmd = Command::new(&py);
    configure_python_child_env(&mut cmd, &py);
    cmd.env("RYJIN_RUST_SUPERVISOR", "1");
    #[cfg(windows)]
    let launcher_exits_early = {
        // Use Python's `subprocess.Popen(..., close_fds=True)` so the background daemon never
        // inherits stdout/stderr pipe handles from `ryjin.exe` (avoiding `Command::output()` hangs).
        // Launch `sys.executable` instead of `py` because a bare name like `python` makes
        // `CreateProcessW` search the base interpreter directory before `PATH`, losing venv packages.
        cmd.args([
            "-c",
            "import os, subprocess, sys; flags = getattr(subprocess, 'CREATE_NEW_PROCESS_GROUP', 0) | getattr(subprocess, 'CREATE_NO_WINDOW', 0); subprocess.Popen([sys.executable, *sys.argv[1:]], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, close_fds=True, creationflags=flags, env=os.environ.copy())",
        ])
        .arg(&script);
        true
    };
    #[cfg(not(windows))]
    let launcher_exits_early = {
        cmd.arg(&script);
        false
    };
    match &ep {
        #[cfg(unix)]
        DaemonEndpoint::UnixSocket(sock) => {
            cmd.arg(sock).arg(root);
        }
        DaemonEndpoint::LoopbackTcp { endpoint_file } => {
            let token = generate_secret_token();
            cmd.arg("--tcp")
                .arg(endpoint_file)
                .arg(root)
                .env("RYJIN_RPC_TOKEN", token);
        }
    }
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("failed to spawn worker host with {}", py.display()))?;

    let wait_budget = startup_budget
        .map(|b| b.min(Duration::from_secs(25)))
        .unwrap_or(Duration::from_secs(25));
    let deadline = Instant::now() + wait_budget;
    while Instant::now() < deadline {
        if let Some(exit) = child.try_wait()?
            && (!launcher_exits_early || !exit.success())
        {
            bail!("Daemon exited prematurely with status {exit}");
        }
        if ep.exists()
            && let Ok(status) = send_rpc_endpoint(&ep, &json!({"cmd": "status"}), None)
        {
            return Ok((ep, true, Some(status)));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    bail!(
        "Timed out waiting for daemon to initialize at {}",
        ep.display_path().display()
    );
}

pub fn stop_daemon(root: &Path, python: Option<&Path>) -> Result<bool> {
    let ep = endpoint_for(root, python);
    if !ep.exists() {
        return Ok(false);
    }
    let tcp_pid = match &ep {
        DaemonEndpoint::LoopbackTcp { endpoint_file } => std::fs::read_to_string(endpoint_file)
            .ok()
            .and_then(|raw| serde_json::from_str::<TcpEndpointMeta>(&raw).ok())
            .map(|m| m.pid),
        #[cfg(unix)]
        DaemonEndpoint::UnixSocket(_) => None,
    };
    let stop_ok = send_rpc_endpoint(&ep, &json!({"cmd": "stop"}), None).is_ok();
    if !stop_ok && let Some(pid) = tcp_pid {
        kill_pid(pid);
    }
    let _ = std::fs::remove_file(ep.display_path());
    Ok(true)
}

pub fn run_passthrough_pytest(
    root: &Path,
    python: Option<&Path>,
    pytest_args: &[String],
    jb_runner_script: Option<&Path>,
) -> Result<ExitStatus> {
    let py = resolve_python(root, python);
    let mut cmd = Command::new(&py);
    configure_python_child_env(&mut cmd, &py);
    cmd.env("RYJIN_RUST_SUPERVISOR", "1");
    cmd.current_dir(root)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    if let Some(jb) = jb_runner_script {
        cmd.arg(jb).args(pytest_args);
    } else {
        cmd.args(["-m", "pytest"]).args(pytest_args);
    }
    let status = cmd
        .status()
        .with_context(|| format!("failed to run passthrough pytest with {}", py.display()))?;
    Ok(status)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn socket_path_isolates_distinct_python_runtimes() {
        let root = Path::new("/tmp");
        let s313 = socket_path_for(root, Some(Path::new("/usr/bin/python3.13")));
        let s314t = socket_path_for(root, Some(Path::new("/usr/bin/python3.14t")));
        assert_ne!(s313, s314t);
    }

    #[test]
    fn script_path_materializes_importable_zygote_host_module() {
        let p = script_path().expect("script_path must succeed");
        assert_eq!(
            p.file_name().and_then(|s| s.to_str()),
            Some("zygote_host.py")
        );
        assert!(p.exists());
    }

    #[cfg(unix)]
    #[test]
    fn resolve_python_preserves_symlink_path_without_canonicalizing() {
        let dir = std::env::temp_dir().join(format!("ryjin_symtest_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let venv_bin = dir.join(".venv").join("bin");
        std::fs::create_dir_all(&venv_bin).unwrap();
        let target = dir.join("real_python");
        std::fs::write(&target, b"").unwrap();
        let link = venv_bin.join("python");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let resolved = resolve_python(&dir, Some(&link));
        assert_eq!(resolved, std::path::absolute(&link).unwrap());
        assert!(resolved.to_string_lossy().contains(".venv/bin/python"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn has_uv_workspace_table_parses_toml_headers_accurately() {
        assert!(has_uv_workspace_table(
            "[tool.uv.workspace ]\nmembers = [\"packages/*\"]\n"
        ));
        assert!(has_uv_workspace_table(
            "[tool.uv]\n[tool.uv.workspace]\nmembers = [\"a\"]\n"
        ));
        assert!(!has_uv_workspace_table(
            "# [tool.uv.workspace]\n[project]\nname = \"demo\"\n"
        ));
        assert!(!has_uv_workspace_table(
            "[project]\ndescription = \"mentions [tool.uv.workspace]\"\n"
        ));
    }

    #[test]
    fn resolve_python_keeps_bare_binary_names_for_path_lookup() {
        let root = Path::new("/tmp/nonexistent_ryjin_root");
        assert_eq!(
            resolve_python(root, Some(Path::new("python3"))),
            PathBuf::from("python3")
        );
        assert_eq!(
            resolve_python(root, Some(Path::new("python"))),
            PathBuf::from("python")
        );
        let rel_with_dir = Path::new("sub/python3");
        assert_eq!(
            resolve_python(root, Some(rel_with_dir)),
            std::path::absolute(rel_with_dir).unwrap()
        );
    }

    #[test]
    fn exchange_framed_streaming_delivers_progress_before_final_response() {
        struct MockStream {
            written: Vec<u8>,
            read_buf: std::io::Cursor<Vec<u8>>,
        }
        impl Read for MockStream {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.read_buf.read(buf)
            }
        }
        impl Write for MockStream {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.written.extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let frames = [
            json!({"stream": "progress", "phase": "collected", "total": 3, "workers": 2}),
            json!({"stream": "progress", "phase": "step", "passed": 3}),
            json!({"ok": true, "passed": 3, "failed": 0}),
        ];
        let mut encoded = Vec::new();
        for f in &frames {
            let bytes = serde_json::to_vec(f).unwrap();
            encoded.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
            encoded.extend_from_slice(&bytes);
        }

        let mut stream = MockStream {
            written: Vec::new(),
            read_buf: std::io::Cursor::new(encoded),
        };
        let mut events = Vec::new();
        let resp = exchange_framed_streaming(&mut stream, &json!({"cmd": "run"}), &mut |ev| {
            events.push(ev.clone());
        })
        .unwrap();

        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["phase"], "collected");
        assert_eq!(events[1]["passed"], 3);
        assert_eq!(resp["ok"], true);
        assert_eq!(resp["passed"], 3);
        assert!(stream.written.len() > 4);
    }
}
