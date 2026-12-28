//! Coverage configuration resolution (`.coveragerc`, `setup.cfg`, `tox.ini`, `pyproject.toml`,
//! and explicit `--cov-config` paths) matching `coverage.py` precedence and filter semantics.

use anyhow::{Result, bail};
use rustc_hash::FxHashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

#[derive(Debug, Clone)]
pub struct ResolvedCovConfig {
    pub sources: Vec<String>,
    pub omit: Vec<String>,
    pub run_include: Vec<String>,
    pub report_include: Vec<String>,
    pub exclude_patterns: Vec<String>,
    pub partial_branch_patterns: Vec<String>,
    pub paths: Vec<Vec<String>>,
    pub data_file: Option<String>,
    pub fail_under: Option<f64>,
    pub branch_enabled: bool,
    pub covdefaults_enabled: bool,
    pub explicit_branch_config: bool,
    pub unknown_plugins: Vec<String>,
    pub python_version: Option<(u32, u32)>,
    pub resolved_source_overrides: FxHashMap<String, Vec<String>>,
}

impl Default for ResolvedCovConfig {
    fn default() -> Self {
        Self {
            sources: Vec::new(),
            omit: Vec::new(),
            run_include: Vec::new(),
            report_include: Vec::new(),
            exclude_patterns: crate::cov_exclude::default_exclude_patterns(),
            partial_branch_patterns: crate::cov_exclude::default_partial_branch_patterns(),
            paths: Vec::new(),
            data_file: None,
            fail_under: None,
            branch_enabled: false,
            covdefaults_enabled: false,
            explicit_branch_config: false,
            unknown_plugins: Vec::new(),
            python_version: None,
            resolved_source_overrides: FxHashMap::default(),
        }
    }
}

impl ResolvedCovConfig {
    /// Return effective `run.include` patterns (`coverage.py` ignores `run.include` when `source` is set).
    pub fn effective_run_include(&self) -> &[String] {
        if self.sources.is_empty() {
            &self.run_include
        } else {
            &[]
        }
    }

    pub fn has_unknown_plugins(&self) -> bool {
        !self.unknown_plugins.is_empty()
    }
}

/// Return true if the resolved Python interpreter can import `module`.
pub fn python_has_module(root: &Path, python: Option<&Path>, module: &str) -> bool {
    static CACHE: OnceLock<Mutex<FxHashMap<(String, String), bool>>> = OnceLock::new();
    let py = crate::daemon::resolve_python(root, python);
    let key = (py.to_string_lossy().into_owned(), module.to_string());
    if let Some(cached) = CACHE
        .get_or_init(|| Mutex::new(FxHashMap::default()))
        .lock()
        .ok()
        .and_then(|m| m.get(&key).copied())
    {
        return cached;
    }
    let script = format!(
        "import importlib.util, sys; sys.exit(0 if importlib.util.find_spec({module:?}) else 1)"
    );
    let mut cmd = std::process::Command::new(&py);
    crate::daemon::configure_python_child_env(&mut cmd, &py);
    let present = cmd
        .args(["-c", &script])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if let Ok(mut m) = CACHE
        .get_or_init(|| Mutex::new(FxHashMap::default()))
        .lock()
    {
        m.insert(key, present);
    }
    present
}

/// Return true if the resolved Python interpreter has `pytest-cov` installed.
pub fn python_has_pytest_cov(root: &Path, python: Option<&Path>) -> bool {
    python_has_module(root, python, "pytest_cov")
}

/// Parse basic pytest summary counts (`passed`, `failed + errors`, `skipped + xfailed + xpassed`).
fn parse_pytest_text_counts(output: &str) -> (u64, u64, u64) {
    let mut passed = 0u64;
    let mut failed = 0u64;
    let mut skipped = 0u64;
    for raw in output.lines().rev() {
        let line = raw.trim();
        if !line.contains(" in ") {
            continue;
        }
        let has_marker = [
            "passed",
            "failed",
            "skipped",
            "error",
            "xfailed",
            "xpassed",
            "no tests ran",
        ]
        .iter()
        .any(|k| line.contains(k));
        if !has_marker {
            continue;
        }
        let mut prev_num: Option<u64> = None;
        for tok in line.split(|c: char| !c.is_ascii_alphanumeric()) {
            if tok.is_empty() {
                continue;
            }
            if let Ok(n) = tok.parse::<u64>() {
                prev_num = Some(n);
                continue;
            }
            if let Some(n) = prev_num.take() {
                match tok {
                    "passed" => passed += n,
                    "failed" | "error" | "errors" => failed += n,
                    "skipped" | "xfailed" | "xpassed" => skipped += n,
                    _ => {}
                }
            }
        }
        break;
    }
    (passed, failed, skipped)
}

/// Run `pytest` passthrough capturing output and returning `(exit_code, passed, failed, skipped)`.
pub fn run_pytest_passthrough_captured(
    root: &Path,
    python: Option<&Path>,
    pytest_args: &[String],
    jb_runner_script: Option<&Path>,
) -> Result<(i32, u64, u64, u64)> {
    let py = crate::daemon::resolve_python(root, python);
    let mut cmd = std::process::Command::new(&py);
    crate::daemon::configure_python_child_env(&mut cmd, &py);
    cmd.current_dir(root);
    if let Some(script) = jb_runner_script {
        cmd.arg(script).args(pytest_args);
    } else {
        cmd.args(["-m", "pytest"]).args(pytest_args);
    }
    let out = cmd.output()?;
    let mut combined = String::from_utf8_lossy(&out.stdout).into_owned();
    combined.push('\n');
    combined.push_str(&String::from_utf8_lossy(&out.stderr));
    let (passed, failed, skipped) = parse_pytest_text_counts(&combined);
    let code = out.status.code().unwrap_or(1);
    Ok((code, passed, failed, skipped))
}

/// Normalize a coverage `source` entry (filesystem path or import module name)
/// to a root-relative POSIX path when it refers to a path inside `root`.
pub fn normalize_cov_source(root: &Path, raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "." {
        return ".".to_string();
    }
    let mut cleaned = trimmed;
    while let Some(rest) = cleaned
        .strip_prefix("./")
        .or_else(|| cleaned.strip_prefix(".\\"))
    {
        cleaned = rest;
    }
    if cleaned.is_empty() {
        return ".".to_string();
    }
    let is_abs = Path::new(trimmed).is_absolute();
    let cand = if is_abs {
        PathBuf::from(trimmed)
    } else {
        root.join(cleaned)
    };
    if is_abs || cand.exists() {
        if let Ok(rel) = cand.strip_prefix(root) {
            let s = rel.to_string_lossy().replace('\\', "/");
            let s = s.trim_end_matches('/');
            return if s.is_empty() {
                ".".to_string()
            } else {
                s.to_string()
            };
        }
        if let (Ok(c_cand), Ok(c_root)) =
            (std::fs::canonicalize(&cand), std::fs::canonicalize(root))
            && let Ok(rel) = c_cand.strip_prefix(&c_root)
        {
            let s = rel.to_string_lossy().replace('\\', "/");
            let s = s.trim_end_matches('/');
            return if s.is_empty() {
                ".".to_string()
            } else {
                s.to_string()
            };
        }
        if let (Ok(a_cand), Ok(a_root)) = (std::path::absolute(&cand), std::path::absolute(root))
            && let Ok(rel) = a_cand.strip_prefix(&a_root)
        {
            let s = rel.to_string_lossy().replace('\\', "/");
            let s = s.trim_end_matches('/');
            return if s.is_empty() {
                ".".to_string()
            } else {
                s.to_string()
            };
        }
    }
    let norm = cleaned.trim_end_matches(['/', '\\']).replace('\\', "/");
    if norm.is_empty() {
        ".".to_string()
    } else {
        norm
    }
}

fn parse_cov_ini_bool(val: &str) -> bool {
    matches!(
        val.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn split_pattern_list(raw: &str) -> Vec<String> {
    raw.split([',', '\n'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn split_line_patterns(raw: &str) -> Vec<String> {
    raw.lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn read_toml_line_list(val: &toml::Value) -> Vec<String> {
    if let Some(arr) = val.as_array() {
        arr.iter()
            .filter_map(toml::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .collect()
    } else if let Some(s) = val.as_str() {
        split_line_patterns(s)
    } else {
        Vec::new()
    }
}

fn read_toml_string_list(val: &toml::Value) -> Vec<String> {
    if let Some(arr) = val.as_array() {
        arr.iter()
            .filter_map(toml::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .collect()
    } else if let Some(s) = val.as_str() {
        split_pattern_list(s)
    } else {
        Vec::new()
    }
}

fn file_has_coverage_section(txt: &str) -> bool {
    txt.lines().any(|line| {
        let t = line.trim();
        t.strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .is_some_and(|hdr| hdr.trim().to_ascii_lowercase().starts_with("coverage:"))
    })
}

fn split_whitespace_pattern_list(raw: &str) -> Vec<String> {
    raw.split(|c: char| c == ',' || c.is_whitespace())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn read_toml_subtract_omit(val: &toml::Value) -> Vec<String> {
    if let Some(arr) = val.as_array() {
        arr.iter()
            .filter_map(toml::Value::as_str)
            .flat_map(split_whitespace_pattern_list)
            .collect()
    } else if let Some(s) = val.as_str() {
        split_whitespace_pattern_list(s)
    } else {
        Vec::new()
    }
}

fn toml_paths_key_order(raw_text: &str, keys: &[&str]) -> Vec<String> {
    let mut positions: FxHashMap<&str, usize> = FxHashMap::default();
    let mut section = String::new();
    for (line_idx, raw_line) in raw_text.lines().enumerate() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix('[')
            && !rest.starts_with('[')
            && let Some(end) = rest.find(']')
        {
            section = rest[..end].trim().to_string();
            continue;
        }
        let Some((lhs, _)) = trimmed.split_once('=') else {
            continue;
        };
        let lhs = lhs.trim();
        let key = if section == "tool.coverage.paths" {
            Some(lhs.trim_matches('"').trim_matches('\''))
        } else if section == "tool.coverage" {
            lhs.strip_prefix("paths.")
                .map(|k| k.trim().trim_matches('"').trim_matches('\''))
        } else {
            None
        };
        if let Some(k) = key
            && keys.contains(&k)
        {
            positions.entry(k).or_insert(line_idx);
        }
    }
    let mut ordered: Vec<(usize, usize, &str)> = keys
        .iter()
        .enumerate()
        .map(|(orig_idx, &k)| (positions.get(k).copied().unwrap_or(usize::MAX), orig_idx, k))
        .collect();
    ordered.sort_by_key(|&(pos, orig_idx, _)| (pos, orig_idx));
    ordered.into_iter().map(|(_, _, k)| k.to_string()).collect()
}

#[allow(clippy::too_many_arguments)]
fn parse_toml_cov_doc(
    root: &Path,
    full: &Path,
    raw_text: &str,
    doc: &toml::Value,
    resolved: &mut ResolvedCovConfig,
    fill_sources: bool,
    fill_fail_under: bool,
    python: Option<&Path>,
) -> Result<()> {
    let Some(cov_tbl) = doc.get("tool").and_then(|t| t.get("coverage")) else {
        return Ok(());
    };
    let mut plugins = Vec::new();
    let mut subtract_omit = Vec::new();
    let mut explicit_branch = None;
    let mut has_explicit_exclude_lines = false;
    let mut exclude_also_extra = Vec::new();
    let mut has_explicit_fail_under = false;

    if let Some(run_tbl) = cov_tbl.get("run") {
        if let Some(p) = run_tbl.get("plugins") {
            plugins.extend(read_toml_string_list(p));
        }
        if let Some(b) = run_tbl.get("branch").and_then(toml::Value::as_bool) {
            explicit_branch = Some(b);
        }
        if let Some(df) = run_tbl
            .get("data_file")
            .and_then(toml::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            resolved.data_file = Some(df.to_string());
        }
        if fill_sources {
            if let Some(src) = run_tbl.get("source") {
                for item in read_toml_string_list(src) {
                    resolved.sources.push(normalize_cov_source(root, &item));
                }
            }
            if let Some(src_pkgs) = run_tbl.get("source_pkgs") {
                for item in read_toml_string_list(src_pkgs) {
                    resolved.sources.push(normalize_cov_source(root, &item));
                }
            }
        }
        if let Some(omit) = run_tbl.get("omit") {
            resolved.omit.extend(read_toml_string_list(omit));
        }
        if let Some(inc) = run_tbl.get("include") {
            resolved.run_include.extend(read_toml_string_list(inc));
        }
    }
    if let Some(cd_tbl) = cov_tbl.get("covdefaults")
        && let Some(sub) = cd_tbl.get("subtract_omit")
    {
        subtract_omit.extend(read_toml_subtract_omit(sub));
    }
    if let Some(paths_tbl) = cov_tbl.get("paths").and_then(toml::Value::as_table) {
        // Preserve declaration order from the TOML source because `toml::Table` iterates alphabetically.
        let keys: Vec<&str> = paths_tbl.keys().map(String::as_str).collect();
        for key in toml_paths_key_order(raw_text, &keys) {
            if let Some(val) = paths_tbl.get(&key) {
                let group = read_toml_string_list(val);
                if group.len() >= 2 {
                    resolved.paths.push(group);
                }
            }
        }
    }
    if let Some(rep_tbl) = cov_tbl.get("report") {
        if let Some(omit) = rep_tbl.get("omit") {
            resolved.omit.extend(read_toml_string_list(omit));
        }
        if let Some(inc) = rep_tbl.get("include") {
            resolved.report_include.extend(read_toml_string_list(inc));
        }
        if let Some(excl) = rep_tbl.get("exclude_lines") {
            has_explicit_exclude_lines = true;
            resolved.exclude_patterns = read_toml_line_list(excl);
        }
        if let Some(also) = rep_tbl.get("exclude_also") {
            let extra = read_toml_line_list(also);
            resolved.exclude_patterns.extend(extra.iter().cloned());
            exclude_also_extra.extend(extra);
        }
        if let Some(pb) = rep_tbl.get("partial_branches") {
            resolved.partial_branch_patterns = read_toml_line_list(pb);
        }
        if let Some(pa) = rep_tbl.get("partial_also") {
            resolved
                .partial_branch_patterns
                .extend(read_toml_line_list(pa));
        }
        if fill_fail_under && let Some(val) = rep_tbl.get("fail_under") {
            has_explicit_fail_under = true;
            let parsed = val
                .as_float()
                .or_else(|| val.as_integer().map(|i| i as f64))
                .or_else(|| val.as_str().and_then(|s| s.trim().parse::<f64>().ok()));
            match parsed {
                Some(pct) => resolved.fail_under = Some(pct),
                None => bail!(
                    "invalid tool.coverage.report.fail_under value in --cov-config `{}`",
                    full.display()
                ),
            }
        }
    }
    crate::cov_defaults::apply_covdefaults_plugins(
        resolved,
        &crate::cov_defaults::CovdefaultsApplyArgs {
            plugins: &plugins,
            subtract_omit: &subtract_omit,
            explicit_branch,
            has_explicit_exclude_lines,
            exclude_also_extra: &exclude_also_extra,
            fill_fail_under,
            has_explicit_fail_under,
            root,
            python,
        },
    );
    if plugins
        .iter()
        .any(|p| p.trim().eq_ignore_ascii_case("coverage_conditional_plugin"))
    {
        let cond_cfg = crate::cov_conditional::parse_toml_conditional_config(cov_tbl);
        crate::cov_conditional::apply_conditional_plugin(resolved, &cond_cfg, root, python);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn parse_ini_cov_text(
    root: &Path,
    full: &Path,
    txt: &str,
    run_sections: &[&str],
    report_sections: &[&str],
    covdefaults_sections: &[&str],
    paths_sections: &[&str],
    resolved: &mut ResolvedCovConfig,
    fill_sources: bool,
    fill_fail_under: bool,
    strict: bool,
    python: Option<&Path>,
) -> Result<()> {
    let mut plugins: Vec<String> = Vec::new();
    let mut subtract_omit: Vec<String> = Vec::new();
    let mut conditional_rules_raw: Vec<String> = Vec::new();
    let mut explicit_branch: Option<bool> = None;
    let mut has_explicit_fail_under = false;
    let mut exclude_lines_override: Option<Vec<String>> = None;
    let mut exclude_also_extra: Vec<String> = Vec::new();
    let mut partial_override: Option<Vec<String>> = None;
    let mut partial_also_extra: Vec<String> = Vec::new();
    let mut section = String::new();
    let mut in_section = false;
    let mut lines = txt.lines().peekable();
    while let Some(line) = lines.next() {
        let t = line.trim();
        if t.is_empty() || t.starts_with(['#', ';']) {
            continue;
        }
        if line.starts_with([' ', '\t']) {
            if strict {
                bail!(
                    "invalid INI indentation in --cov-config `{}`: `{t}`",
                    full.display()
                );
            }
            continue;
        }
        if let Some(h) = t.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            section = h.trim().to_ascii_lowercase();
            in_section = true;
            continue;
        }
        if !in_section {
            if strict {
                bail!(
                    "invalid INI syntax in --cov-config `{}`: missing section header before `{t}`",
                    full.display()
                );
            }
            continue;
        }
        let sep_pos = match (t.find('='), t.find(':')) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let Some(pos) = sep_pos else {
            if strict {
                bail!(
                    "invalid INI syntax in --cov-config `{}`: expected key/value at `{t}`",
                    full.display()
                );
            }
            continue;
        };
        let key = t[..pos].trim().to_ascii_lowercase();
        let mut val = t[pos + 1..].trim().to_string();
        while let Some(next_line) = lines.peek() {
            let nt = next_line.trim();
            if nt.is_empty() || nt.starts_with(['#', ';']) {
                lines.next();
                continue;
            }
            if next_line.starts_with([' ', '\t']) {
                lines.next();
                if !val.is_empty() {
                    val.push('\n');
                }
                val.push_str(nt);
            } else {
                break;
            }
        }
        let in_run = run_sections.contains(&section.as_str());
        let in_rep = report_sections.contains(&section.as_str());
        let in_cd = covdefaults_sections.contains(&section.as_str());
        let in_paths = paths_sections.contains(&section.as_str());
        let in_cond = matches!(
            section.as_str(),
            "coverage_conditional_plugin" | "coverage:coverage_conditional_plugin"
        );
        if in_paths {
            let group = split_line_patterns(&val);
            if group.len() >= 2 {
                resolved.paths.push(group);
            }
        } else if in_cond && key == "rules" {
            conditional_rules_raw.push(val);
        } else if in_run && key == "plugins" {
            plugins.extend(split_pattern_list(&val));
        } else if in_run && key == "branch" {
            explicit_branch = Some(parse_cov_ini_bool(&val));
        } else if in_run && key == "data_file" {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                resolved.data_file = Some(trimmed.to_string());
            }
        } else if in_run && (key == "source" || key == "source_pkgs") && fill_sources {
            resolved.sources.extend(
                split_pattern_list(&val)
                    .into_iter()
                    .map(|s| normalize_cov_source(root, &s)),
            );
        } else if (in_run || in_rep) && key == "omit" {
            resolved.omit.extend(split_pattern_list(&val));
        } else if in_run && key == "include" {
            resolved.run_include.extend(split_pattern_list(&val));
        } else if in_rep && key == "include" {
            resolved.report_include.extend(split_pattern_list(&val));
        } else if in_cd && key == "subtract_omit" {
            subtract_omit.extend(split_whitespace_pattern_list(&val));
        } else if in_rep && key == "exclude_lines" {
            exclude_lines_override = Some(split_line_patterns(&val));
        } else if in_rep && key == "exclude_also" {
            exclude_also_extra.extend(split_line_patterns(&val));
        } else if in_rep && key == "partial_branches" {
            partial_override = Some(split_line_patterns(&val));
        } else if in_rep && key == "partial_also" {
            partial_also_extra.extend(split_line_patterns(&val));
        } else if in_rep && key == "fail_under" && fill_fail_under {
            has_explicit_fail_under = true;
            match val.parse::<f64>() {
                Ok(pct) => resolved.fail_under = Some(pct),
                Err(e) if strict => bail!(
                    "invalid fail_under `{val}` in --cov-config `{}`: {e}",
                    full.display()
                ),
                Err(_) => {}
            }
        }
    }
    let has_explicit_exclude_lines = exclude_lines_override.is_some();
    if let Some(override_pats) = exclude_lines_override {
        resolved.exclude_patterns = override_pats;
    }
    if !exclude_also_extra.is_empty() {
        resolved.exclude_patterns.extend(exclude_also_extra.clone());
    }
    if let Some(override_pb) = partial_override {
        resolved.partial_branch_patterns = override_pb;
    }
    if !partial_also_extra.is_empty() {
        resolved.partial_branch_patterns.extend(partial_also_extra);
    }
    crate::cov_defaults::apply_covdefaults_plugins(
        resolved,
        &crate::cov_defaults::CovdefaultsApplyArgs {
            plugins: &plugins,
            subtract_omit: &subtract_omit,
            explicit_branch,
            has_explicit_exclude_lines,
            exclude_also_extra: &exclude_also_extra,
            fill_fail_under,
            has_explicit_fail_under,
            root,
            python,
        },
    );
    if plugins
        .iter()
        .any(|p| p.trim().eq_ignore_ascii_case("coverage_conditional_plugin"))
        && !conditional_rules_raw.is_empty()
    {
        let mut cond_cfg = crate::cov_conditional::ConditionalPluginConfig::default();
        for raw_rules in &conditional_rules_raw {
            cond_cfg
                .rules
                .extend(crate::cov_conditional::parse_ini_conditional_rules(
                    raw_rules,
                ));
        }
        crate::cov_conditional::apply_conditional_plugin(resolved, &cond_cfg, root, python);
    }
    Ok(())
}

/// Resolve the active coverage configuration without falling through to lower-priority files.
pub fn resolve_cov_config(
    root: &Path,
    cov_config: Option<&Path>,
    cli_sources: &[String],
    cli_fail_under: Option<f64>,
) -> Result<ResolvedCovConfig> {
    resolve_cov_config_with_python(root, cov_config, cli_sources, cli_fail_under, None)
}

/// Resolve the active coverage configuration using an explicit Python interpreter for version pragmas.
pub fn resolve_cov_config_with_python(
    root: &Path,
    cov_config: Option<&Path>,
    cli_sources: &[String],
    cli_fail_under: Option<f64>,
    python: Option<&Path>,
) -> Result<ResolvedCovConfig> {
    let mut resolved = ResolvedCovConfig {
        sources: cli_sources
            .iter()
            .map(|s| normalize_cov_source(root, s))
            .collect(),
        fail_under: cli_fail_under,
        python_version: crate::cov_defaults::detect_python_minor_version(root, python),
        ..ResolvedCovConfig::default()
    };
    let fill_sources = resolved.sources.is_empty();
    let fill_fail_under = resolved.fail_under.is_none();

    if let Some(cfg_path) = cov_config {
        let raw = cfg_path.to_string_lossy();
        if raw == "/dev/null" || raw.eq_ignore_ascii_case("NUL") {
            return Ok(resolved);
        }
        let full = if cfg_path.is_absolute() {
            cfg_path.to_path_buf()
        } else {
            root.join(cfg_path)
        };
        let txt = std::fs::read_to_string(&full).map_err(|e| {
            anyhow::anyhow!("failed to read --cov-config `{}`: {e}", full.display())
        })?;
        if full.extension().and_then(|e| e.to_str()) == Some("toml") {
            let doc = toml::from_str::<toml::Value>(&txt).map_err(|e| {
                anyhow::anyhow!("invalid TOML in --cov-config `{}`: {e}", full.display())
            })?;
            parse_toml_cov_doc(
                root,
                &full,
                &txt,
                &doc,
                &mut resolved,
                fill_sources,
                fill_fail_under,
                python,
            )?;
        } else {
            parse_ini_cov_text(
                root,
                &full,
                &txt,
                &["run", "coverage:run"],
                &["report", "coverage:report"],
                &["covdefaults", "coverage:covdefaults"],
                &["paths", "coverage:paths"],
                &mut resolved,
                fill_sources,
                fill_fail_under,
                true,
                python,
            )?;
        }
        return Ok(resolved);
    }

    // Match coverage.py precedence: stop immediately at the first active config file.
    let rc_path = root.join(".coveragerc");
    if rc_path.is_file() {
        if let Ok(txt) = std::fs::read_to_string(&rc_path) {
            parse_ini_cov_text(
                root,
                &rc_path,
                &txt,
                &["run", "coverage:run"],
                &["report", "coverage:report"],
                &["covdefaults", "coverage:covdefaults"],
                &["paths", "coverage:paths"],
                &mut resolved,
                fill_sources,
                fill_fail_under,
                false,
                python,
            )?;
        }
        return Ok(resolved);
    }
    for name in ["setup.cfg", "tox.ini"] {
        let p = root.join(name);
        if p.is_file()
            && let Ok(txt) = std::fs::read_to_string(&p)
            && file_has_coverage_section(&txt)
        {
            parse_ini_cov_text(
                root,
                &p,
                &txt,
                &["coverage:run"],
                &["coverage:report"],
                &["coverage:covdefaults"],
                &["coverage:paths"],
                &mut resolved,
                fill_sources,
                fill_fail_under,
                false,
                python,
            )?;
            return Ok(resolved);
        }
    }
    let pp = root.join("pyproject.toml");
    if pp.is_file()
        && let Ok(txt) = std::fs::read_to_string(&pp)
        && let Ok(doc) = toml::from_str::<toml::Value>(&txt)
        && doc.get("tool").and_then(|t| t.get("coverage")).is_some()
    {
        parse_toml_cov_doc(
            root,
            &pp,
            &txt,
            &doc,
            &mut resolved,
            fill_sources,
            fill_fail_under,
            python,
        )?;
    }
    Ok(resolved)
}

fn seg_glob_match(pat: &[char], text: &[char]) -> bool {
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_pi, mut star_ti) = (None, 0usize);
    while ti < text.len() {
        if pi < pat.len() && pat[pi] == '?' {
            pi += 1;
            ti += 1;
        } else if pi < pat.len() && pat[pi] == '*' {
            star_pi = Some(pi);
            pi += 1;
            star_ti = ti;
        } else if pi < pat.len()
            && pat[pi] == '['
            && let Some(end_rel) = pat[pi + 1..].iter().position(|&c| c == ']')
        {
            let cls = &pat[pi + 1..pi + 1 + end_rel];
            let (neg, body) = match cls.first() {
                Some(&'!' | &'^') => (true, &cls[1..]),
                _ => (false, cls),
            };
            let ch = text[ti];
            let mut hit = false;
            let mut k = 0usize;
            while k < body.len() {
                if k + 2 < body.len() && body[k + 1] == '-' {
                    if ch >= body[k] && ch <= body[k + 2] {
                        hit = true;
                    }
                    k += 3;
                } else {
                    if ch == body[k] {
                        hit = true;
                    }
                    k += 1;
                }
            }
            if hit != neg {
                pi += 2 + end_rel;
                ti += 1;
            } else if let Some(sp) = star_pi {
                pi = sp + 1;
                star_ti += 1;
                ti = star_ti;
            } else {
                return false;
            }
        } else if pi < pat.len() && pat[pi] == text[ti] {
            pi += 1;
            ti += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < pat.len() && pat[pi] == '*' {
        pi += 1;
    }
    pi == pat.len()
}

fn cov_segs_match(pat_segs: &[&str], path_segs: &[&str], pat_idx: usize) -> bool {
    if pat_idx == pat_segs.len() {
        return path_segs.is_empty();
    }
    let seg = pat_segs[pat_idx];
    let is_all_stars = !seg.is_empty() && seg.bytes().all(|b| b == b'*');
    if seg == "**" || (pat_idx == 0 && is_all_stars) {
        if cov_segs_match(pat_segs, path_segs, pat_idx + 1) {
            return true;
        }
        if !path_segs.is_empty() {
            return cov_segs_match(pat_segs, &path_segs[1..], pat_idx);
        }
        return false;
    }
    if pat_idx + 1 == pat_segs.len() && is_all_stars {
        return !path_segs.is_empty();
    }
    if path_segs.is_empty() {
        return false;
    }
    let pc: Vec<char> = seg.chars().collect();
    let tc: Vec<char> = path_segs[0].chars().collect();
    seg_glob_match(&pc, &tc) && cov_segs_match(pat_segs, &path_segs[1..], pat_idx + 1)
}

fn cov_glob_match_raw(pat: &str, candidate: &str) -> bool {
    let norm_pat = if pat.contains('/') {
        pat.to_string()
    } else {
        format!("**/{pat}")
    };
    let pat_segs: Vec<&str> = norm_pat.split('/').filter(|s| !s.is_empty()).collect();
    let path_segs: Vec<&str> = candidate.split('/').filter(|s| !s.is_empty()).collect();
    cov_segs_match(&pat_segs, &path_segs, 0)
}

fn cov_pattern_matches(root: &Path, rel_posix: &str, abs_posix: &str, raw_pat: &str) -> bool {
    let mut pat = raw_pat.replace('\\', "/");
    while let Some(rest) = pat.strip_prefix("./") {
        pat = rest.to_string();
    }
    if pat.is_empty() {
        return false;
    }
    if cov_glob_match_raw(&pat, rel_posix) || cov_glob_match_raw(&pat, abs_posix) {
        return true;
    }
    if !pat.starts_with(['*', '?']) && !Path::new(&pat).is_absolute() {
        let abs_pat = std::path::absolute(root.join(&pat))
            .unwrap_or_else(|_| root.join(&pat))
            .to_string_lossy()
            .replace('\\', "/");
        if cov_glob_match_raw(&abs_pat, abs_posix) {
            return true;
        }
    }
    false
}

/// Apply `coverage.py`-compatible `omit`, `run.include`, and `report.include` filters.
pub fn matches_cov_file_filters(
    root: &Path,
    rel_posix: &str,
    omit: &[String],
    run_include: &[String],
    report_include: &[String],
) -> bool {
    if omit.is_empty() && run_include.is_empty() && report_include.is_empty() {
        return true;
    }
    let abs_posix = std::path::absolute(root.join(rel_posix))
        .unwrap_or_else(|_| root.join(rel_posix))
        .to_string_lossy()
        .replace('\\', "/");
    if omit
        .iter()
        .any(|pat| cov_pattern_matches(root, rel_posix, &abs_posix, pat))
    {
        return false;
    }
    if !run_include.is_empty()
        && !run_include
            .iter()
            .any(|pat| cov_pattern_matches(root, rel_posix, &abs_posix, pat))
    {
        return false;
    }
    if !report_include.is_empty()
        && !report_include
            .iter()
            .any(|pat| cov_pattern_matches(root, rel_posix, &abs_posix, pat))
    {
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toml_paths_key_order_preserves_declaration_order() {
        let tbl = "[tool.coverage.paths]\nsource = [\"src\", \".tox/*/lib/python*/site-packages\"]\nother = [\".\", \"*/repo\"]\n";
        assert_eq!(
            toml_paths_key_order(tbl, &["other", "source"]),
            vec!["source".to_string(), "other".to_string()]
        );
        let dotted = "[tool.coverage]\npaths.source = [\"src\", \".tox/*/lib/python*/site-packages\"]\npaths.other = [\".\", \"*/repo\"]\n";
        assert_eq!(
            toml_paths_key_order(dotted, &["other", "source"]),
            vec!["source".to_string(), "other".to_string()]
        );
    }
}
