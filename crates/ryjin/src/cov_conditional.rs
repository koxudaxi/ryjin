//! Native `coverage_conditional_plugin` support: evaluates conditional `omit` and `rules`
//! expressions against the target Python environment matching upstream plugin semantics.

use crate::cov_config::ResolvedCovConfig;
use rustc_hash::{FxHashMap, FxHashSet};
use std::path::Path;
use std::sync::{Mutex, OnceLock};

#[derive(Debug, Default, Clone)]
pub struct ConditionalPluginConfig {
    /// Conditional omit entries: `(expression, omit_patterns)`.
    pub omits: Vec<(String, Vec<String>)>,
    /// Conditional exclusion rule entries: `(pragma_marker, expression)`.
    pub rules: Vec<(String, String)>,
}

impl ConditionalPluginConfig {
    pub fn is_empty(&self) -> bool {
        self.omits.is_empty() && self.rules.is_empty()
    }
}

/// Parse `[tool.coverage.coverage_conditional_plugin]` from a `pyproject.toml` coverage table.
pub fn parse_toml_conditional_config(cov_tbl: &toml::Value) -> ConditionalPluginConfig {
    let mut cfg = ConditionalPluginConfig::default();
    let Some(plugin_tbl) = cov_tbl
        .get("coverage_conditional_plugin")
        .and_then(toml::Value::as_table)
    else {
        return cfg;
    };

    if let Some(omit_tbl) = plugin_tbl.get("omit").and_then(toml::Value::as_table) {
        for (expr, val) in omit_tbl {
            let expr = expr.trim();
            if expr.is_empty() {
                continue;
            }
            let patterns: Vec<String> = match val {
                toml::Value::String(s) => {
                    let t = s.trim();
                    if t.is_empty() {
                        Vec::new()
                    } else {
                        vec![t.to_string()]
                    }
                }
                toml::Value::Array(arr) => arr
                    .iter()
                    .filter_map(toml::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect(),
                _ => Vec::new(),
            };
            if !patterns.is_empty() {
                cfg.omits.push((expr.to_string(), patterns));
            }
        }
    }

    if let Some(rules_tbl) = plugin_tbl.get("rules").and_then(toml::Value::as_table) {
        for (marker, val) in rules_tbl {
            let marker = marker.trim();
            if marker.is_empty() {
                continue;
            }
            if let Some(expr) = val.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                cfg.rules.push((marker.to_string(), expr.to_string()));
            }
        }
    }

    cfg
}

/// Parse INI `rules =` entries of the form `"<expr>": <marker>` from `[coverage:coverage_conditional_plugin]`.
pub fn parse_ini_conditional_rules(raw: &str) -> Vec<(String, String)> {
    let mut rules = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with(['#', ';']) {
            continue;
        }
        let Some((lhs, rhs)) = trimmed.rsplit_once(':') else {
            continue;
        };
        let marker = rhs.trim();
        let mut expr = lhs.trim();
        if expr.len() >= 2
            && ((expr.starts_with('"') && expr.ends_with('"'))
                || (expr.starts_with('\'') && expr.ends_with('\'')))
        {
            expr = &expr[1..expr.len() - 1];
        }
        let expr = expr.trim();
        if !marker.is_empty() && !expr.is_empty() {
            rules.push((marker.to_string(), expr.to_string()));
        }
    }
    rules
}

const EVAL_SCRIPT: &str = r#"
import importlib, importlib.metadata, json, os, platform, re, sys

def _fallback_env():
    env = {
        "os_name": os.name,
        "sys_platform": sys.platform,
        "platform_machine": platform.machine(),
        "platform_python_implementation": platform.python_implementation(),
        "platform_release": platform.release(),
        "platform_system": platform.system(),
        "platform_version": platform.version(),
        "python_version": ".".join(platform.python_version_tuple()[:2]),
        "python_full_version": platform.python_version(),
        "implementation_name": sys.implementation.name,
        "sys_version_info": sys.version_info,
        "os_environ": os.environ,
        "sys": sys,
    }
    def _is_installed(pkg):
        try:
            importlib.import_module(pkg)
            return True
        except ImportError:
            return False
    def _package_version(pkg):
        raw = importlib.metadata.version(pkg)
        try:
            from packaging import version as _pv
            return _pv.parse(raw).release
        except Exception:
            m = re.match(r"^\d+(?:\.\d+)*", raw)
            return tuple(int(p) for p in m.group(0).split(".")) if m else ()
    env["is_installed"] = _is_installed
    env["package_version"] = _package_version
    return env

try:
    from coverage_conditional_plugin import get_env_info as _get_env
    _base_env = _get_env()
except Exception:
    _base_env = _fallback_env()

exprs = json.loads(sys.argv[1])
out = []
for code in exprs:
    try:
        out.append(bool(eval(code, dict(_base_env))))
    except Exception:
        out.append(False)
print(json.dumps(out))
"#;

fn eval_expressions_in_python(
    root: &Path,
    python: Option<&Path>,
    exprs: &[String],
) -> FxHashMap<String, bool> {
    if exprs.is_empty() {
        return FxHashMap::default();
    }
    let py = crate::daemon::resolve_python(root, python);
    let mut unique: Vec<String> = Vec::new();
    let mut seen: FxHashSet<&str> = FxHashSet::default();
    for e in exprs {
        if seen.insert(e.as_str()) {
            unique.push(e.clone());
        }
    }
    let Ok(payload) = serde_json::to_string(&unique) else {
        return FxHashMap::default();
    };

    type EvalCache = Mutex<FxHashMap<(String, String), Vec<bool>>>;
    static CACHE: OnceLock<EvalCache> = OnceLock::new();
    let cache_key = (py.to_string_lossy().into_owned(), payload.clone());
    if let Some(cached) = CACHE
        .get_or_init(|| Mutex::new(FxHashMap::default()))
        .lock()
        .ok()
        .and_then(|m| m.get(&cache_key).cloned())
    {
        return unique.into_iter().zip(cached).collect();
    }

    let mut cmd = std::process::Command::new(&py);
    crate::daemon::configure_python_child_env(&mut cmd, &py);
    let out = cmd
        .args(["-c", EVAL_SCRIPT, &payload])
        .stderr(std::process::Stdio::null())
        .output()
        .ok();
    let flags: Vec<bool> = out
        .filter(|o| o.status.success())
        .and_then(|o| serde_json::from_slice::<Vec<bool>>(&o.stdout).ok())
        .filter(|v| v.len() == unique.len())
        .unwrap_or_else(|| vec![false; unique.len()]);

    if let Ok(mut m) = CACHE
        .get_or_init(|| Mutex::new(FxHashMap::default()))
        .lock()
    {
        m.insert(cache_key, flags.clone());
    }
    unique.into_iter().zip(flags).collect()
}

fn extend_unique(target: &mut Vec<String>, extras: impl IntoIterator<Item = String>) {
    let mut seen: FxHashSet<String> = target.iter().cloned().collect();
    for item in extras {
        if seen.insert(item.clone()) {
            target.push(item);
        }
    }
}

/// Evaluate configured `coverage_conditional_plugin` omits and rules and merge them into `resolved`.
pub fn apply_conditional_plugin(
    resolved: &mut ResolvedCovConfig,
    cfg: &ConditionalPluginConfig,
    root: &Path,
    python: Option<&Path>,
) {
    if cfg.is_empty() {
        return;
    }
    let mut exprs = Vec::with_capacity(cfg.omits.len() + cfg.rules.len());
    for (expr, _) in &cfg.omits {
        exprs.push(expr.clone());
    }
    for (_, expr) in &cfg.rules {
        exprs.push(expr.clone());
    }
    let results = eval_expressions_in_python(root, python, &exprs);

    for (expr, patterns) in &cfg.omits {
        if results.get(expr).copied().unwrap_or(false) {
            extend_unique(&mut resolved.omit, patterns.iter().cloned());
        }
    }
    for (marker, expr) in &cfg.rules {
        if results.get(expr).copied().unwrap_or(false) {
            extend_unique(
                &mut resolved.exclude_patterns,
                std::iter::once(marker.clone()),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_toml_and_ini_conditional_configs() {
        let doc: toml::Value = toml::from_str(
            r#"
[tool.coverage.coverage_conditional_plugin.omit]
"sys_platform != 'win32'" = ["pkg/asyncio.py"]
"not is_installed('zttp')" = "pkg/zttp.py"

[tool.coverage.coverage_conditional_plugin.rules]
py-not-win32 = "sys_platform != 'win32'"
py-win32 = "sys_platform == 'win32'"
"#,
        )
        .unwrap();
        let cov_tbl = doc.get("tool").unwrap().get("coverage").unwrap();
        let parsed = parse_toml_conditional_config(cov_tbl);
        assert_eq!(parsed.omits.len(), 2);
        assert_eq!(parsed.rules.len(), 2);

        let ini_rules = parse_ini_conditional_rules(
            r#"
"sys_version_info >= (3, 12)": py-gte-312
'sys_platform != "win32"': py-not-win32
"#,
        );
        assert_eq!(
            ini_rules,
            vec![
                (
                    "py-gte-312".to_string(),
                    "sys_version_info >= (3, 12)".to_string()
                ),
                (
                    "py-not-win32".to_string(),
                    "sys_platform != \"win32\"".to_string()
                ),
            ]
        );
    }
}
