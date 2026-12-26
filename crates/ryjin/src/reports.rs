//! Atomic supervisor-side JUnit XML (`xunit2`) and CTRF JSON report writers plus
//! pytest configuration parsing for report paths and suite metadata.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TestCaseRecord {
    #[serde(default)]
    pub node_id: String,
    #[serde(default)]
    pub file: String,
    #[serde(default)]
    pub classname: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub duration_ms: f64,
    #[serde(default)]
    pub retries: usize,
    #[serde(default)]
    pub flaky: bool,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub trace: Option<String>,
    #[serde(default)]
    pub stdout: Option<String>,
    #[serde(default)]
    pub stderr: Option<String>,
    #[serde(default)]
    pub rerun_traces: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfiguredReportOptions {
    pub junit_suite_name: String,
    pub junitxml: Option<PathBuf>,
    pub ctrf: Option<PathBuf>,
}

impl Default for ConfiguredReportOptions {
    fn default() -> Self {
        Self {
            junit_suite_name: "pytest".to_string(),
            junitxml: None,
            ctrf: None,
        }
    }
}

fn split_addopts(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    for ch in raw.chars() {
        match quote {
            Some(q) if ch == q => quote = None,
            Some(_) => cur.push(ch),
            None if ch == '\'' || ch == '"' => quote = Some(ch),
            None if ch.is_whitespace() => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            None => cur.push(ch),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn read_ini_option(path: &Path, target_key: &str) -> Option<String> {
    let content = std::fs::read_to_string(path).ok()?;
    let mut in_section = false;
    let mut lines = content.lines().peekable();
    while let Some(line) = lines.next() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
            continue;
        }
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            let hdr = trimmed.trim_matches(|c| c == '[' || c == ']').trim();
            in_section = matches!(hdr, "pytest" | "tool:pytest");
            continue;
        }
        if !in_section {
            continue;
        }
        if let Some((key, val)) = trimmed.split_once('=')
            && key.trim() == target_key
        {
            let mut combined = val.trim().to_string();
            while let Some(next) = lines.peek() {
                if next.starts_with(' ') || next.starts_with('\t') {
                    let cont = next.trim();
                    if !cont.is_empty() && !cont.starts_with('#') && !cont.starts_with(';') {
                        if !combined.is_empty() {
                            combined.push(' ');
                        }
                        combined.push_str(cont);
                    }
                    lines.next();
                } else {
                    break;
                }
            }
            return Some(combined);
        }
    }
    None
}

fn read_pyproject_pytest_table(root: &Path) -> Option<toml::Table> {
    let text = std::fs::read_to_string(root.join("pyproject.toml")).ok()?;
    let tbl = toml::from_str::<toml::Table>(&text).ok()?;
    let pytest_tbl = tbl.get("tool")?.get("pytest")?.as_table()?;
    let ini_tbl = pytest_tbl
        .get("ini_options")
        .and_then(toml::Value::as_table)
        .unwrap_or(pytest_tbl);
    Some(ini_tbl.clone())
}

fn read_config_option(root: &Path, key: &str) -> Option<String> {
    for cfg_name in [
        "pytest.ini",
        ".pytest.ini",
        "pyproject.toml",
        "tox.ini",
        "setup.cfg",
    ] {
        if cfg_name == "pyproject.toml" {
            if let Some(tbl) = read_pyproject_pytest_table(root)
                && let Some(val) = tbl.get(key).and_then(toml::Value::as_str)
            {
                return Some(val.trim().to_string());
            }
        } else if let Some(val) = read_ini_option(&root.join(cfg_name), key) {
            return Some(val.trim().to_string());
        }
    }
    None
}

fn read_config_addopts_tokens(root: &Path) -> Option<Vec<String>> {
    for cfg_name in [
        "pytest.ini",
        ".pytest.ini",
        "pyproject.toml",
        "tox.ini",
        "setup.cfg",
    ] {
        if cfg_name == "pyproject.toml" {
            if let Some(tbl) = read_pyproject_pytest_table(root)
                && let Some(addopts) = tbl.get("addopts")
            {
                let tokens = if let Some(arr) = addopts.as_array() {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                        .collect()
                } else if let Some(s) = addopts.as_str() {
                    split_addopts(s)
                } else {
                    Vec::new()
                };
                return Some(tokens);
            }
        } else if let Some(raw) = read_ini_option(&root.join(cfg_name), "addopts") {
            return Some(split_addopts(&raw));
        }
    }
    None
}

pub(crate) fn extract_report_paths_from_tokens(
    tokens: &[String],
) -> (Option<PathBuf>, Option<PathBuf>) {
    let mut junitxml = None;
    let mut ctrf = None;
    let mut i = 0usize;
    while i < tokens.len() {
        let tok = tokens[i].as_str();
        if matches!(tok, "--junitxml" | "--junit-xml") && i + 1 < tokens.len() {
            let val = tokens[i + 1].trim();
            if !val.is_empty() {
                junitxml = Some(PathBuf::from(val));
            }
            i += 2;
            continue;
        }
        if let Some(rest) = tok
            .strip_prefix("--junitxml=")
            .or_else(|| tok.strip_prefix("--junit-xml="))
        {
            let val = rest.trim();
            if !val.is_empty() {
                junitxml = Some(PathBuf::from(val));
            }
            i += 1;
            continue;
        }
        if tok == "--ctrf" && i + 1 < tokens.len() {
            let val = tokens[i + 1].trim();
            if !val.is_empty() {
                ctrf = Some(PathBuf::from(val));
            }
            i += 2;
            continue;
        }
        if let Some(rest) = tok.strip_prefix("--ctrf=") {
            let val = rest.trim();
            if !val.is_empty() {
                ctrf = Some(PathBuf::from(val));
            }
            i += 1;
            continue;
        }
        i += 1;
    }
    (junitxml, ctrf)
}

pub fn read_configured_report_options(
    root: &Path,
    override_ini: &[String],
) -> ConfiguredReportOptions {
    let mut suite_override = None;
    let mut addopts_override = None;
    for ov in override_ini {
        if let Some((key, val)) = ov.split_once('=') {
            match key.trim() {
                "junit_suite_name" => suite_override = Some(val.trim().to_string()),
                "addopts" => addopts_override = Some(split_addopts(val)),
                _ => {}
            }
        }
    }

    let junit_suite_name = suite_override
        .or_else(|| read_config_option(root, "junit_suite_name"))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "pytest".to_string());

    let addopts_tokens = addopts_override
        .or_else(|| read_config_addopts_tokens(root))
        .unwrap_or_default();
    let (junitxml, ctrf) = extract_report_paths_from_tokens(&addopts_tokens);

    ConfiguredReportOptions {
        junit_suite_name,
        junitxml,
        ctrf,
    }
}

pub fn current_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis().min(u64::MAX as u128) as u64)
}

pub fn format_iso8601_utc(epoch_ms: u64) -> String {
    let total_secs = epoch_ms / 1000;
    let millis = epoch_ms % 1000;
    let days = (total_secs / 86_400) as i64;
    let secs_of_day = total_secs % 86_400;
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;

    // Howard Hinnant civil-from-days algorithm relative to 1970-01-01.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };

    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        let code = ch as u32;
        if matches!(code, 0x00..=0x08 | 0x0B | 0x0C | 0x0E..=0x1F) {
            continue;
        }
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

fn detect_hostname() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "localhost".to_string())
}

fn write_atomically(path: &Path, contents: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("report");
    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(".{file_name}.{}.{seq}.tmp", std::process::id());
    let tmp_path = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(tmp_name),
        _ => PathBuf::from(tmp_name),
    };
    if let Err(err) = std::fs::write(&tmp_path, contents) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err.into());
    }
    if let Err(err) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err.into());
    }
    Ok(())
}

fn render_junit_xml(
    suite_name: &str,
    cases: &[TestCaseRecord],
    wall_ms: f64,
    timestamp_iso: &str,
) -> String {
    let errors = cases.iter().filter(|c| c.status == "error").count();
    let failures = cases.iter().filter(|c| c.status == "failed").count();
    let skipped = cases
        .iter()
        .filter(|c| matches!(c.status.as_str(), "skipped" | "xfailed"))
        .count();
    let suite_time = if wall_ms.is_finite() && wall_ms > 0.0 {
        wall_ms / 1000.0
    } else {
        0.0
    };
    let hostname = detect_hostname();

    let mut xml = String::new();
    let _ = writeln!(xml, r#"<?xml version="1.0" encoding="utf-8"?>"#);
    let _ = writeln!(xml, r#"<testsuites name="pytest tests">"#);
    if cases.is_empty() {
        let _ = writeln!(
            xml,
            r#"  <testsuite name="{}" errors="{errors}" failures="{failures}" skipped="{skipped}" tests="0" time="{suite_time:.3}" timestamp="{}" hostname="{}"/>"#,
            xml_escape(suite_name),
            xml_escape(timestamp_iso),
            xml_escape(&hostname),
        );
        let _ = writeln!(xml, "</testsuites>");
        return xml;
    }

    let _ = writeln!(
        xml,
        r#"  <testsuite name="{}" errors="{errors}" failures="{failures}" skipped="{skipped}" tests="{}" time="{suite_time:.3}" timestamp="{}" hostname="{}">"#,
        xml_escape(suite_name),
        cases.len(),
        xml_escape(timestamp_iso),
        xml_escape(&hostname),
    );

    for case in cases {
        let case_time = if case.duration_ms.is_finite() && case.duration_ms > 0.0 {
            case.duration_ms / 1000.0
        } else {
            0.0
        };
        let mut system_out = String::new();
        if let Some(stdout) = case.stdout.as_deref()
            && !stdout.is_empty()
        {
            system_out.push_str(stdout);
        }
        for (idx, trace) in case.rerun_traces.iter().enumerate() {
            if !system_out.is_empty() && !system_out.ends_with('\n') {
                system_out.push('\n');
            }
            let _ = write!(system_out, "[rerun #{}]\n{trace}", idx + 1);
        }
        let stderr = case.stderr.as_deref().filter(|s| !s.is_empty());
        let has_children = matches!(
            case.status.as_str(),
            "failed" | "error" | "skipped" | "xfailed"
        ) || !system_out.is_empty()
            || stderr.is_some();

        if !has_children {
            if case.file.is_empty() {
                let _ = writeln!(
                    xml,
                    r#"    <testcase classname="{}" name="{}" time="{case_time:.3}"/>"#,
                    xml_escape(&case.classname),
                    xml_escape(&case.name),
                );
            } else {
                let _ = writeln!(
                    xml,
                    r#"    <testcase classname="{}" name="{}" file="{}" time="{case_time:.3}"/>"#,
                    xml_escape(&case.classname),
                    xml_escape(&case.name),
                    xml_escape(&case.file),
                );
            }
            continue;
        }

        if case.file.is_empty() {
            let _ = writeln!(
                xml,
                r#"    <testcase classname="{}" name="{}" time="{case_time:.3}">"#,
                xml_escape(&case.classname),
                xml_escape(&case.name),
            );
        } else {
            let _ = writeln!(
                xml,
                r#"    <testcase classname="{}" name="{}" file="{}" time="{case_time:.3}">"#,
                xml_escape(&case.classname),
                xml_escape(&case.name),
                xml_escape(&case.file),
            );
        }

        match case.status.as_str() {
            "failed" => {
                let message = case.message.as_deref().unwrap_or("");
                let body = case
                    .trace
                    .as_deref()
                    .or(case.message.as_deref())
                    .unwrap_or("");
                let _ = writeln!(
                    xml,
                    r#"      <failure message="{}">{}</failure>"#,
                    xml_escape(message),
                    xml_escape(body),
                );
            }
            "error" => {
                let message = case.message.as_deref().unwrap_or("");
                let body = case
                    .trace
                    .as_deref()
                    .or(case.message.as_deref())
                    .unwrap_or("");
                let _ = writeln!(
                    xml,
                    r#"      <error message="{}">{}</error>"#,
                    xml_escape(message),
                    xml_escape(body),
                );
            }
            "xfailed" => {
                let message = case.message.as_deref().unwrap_or("");
                let body = case.trace.as_deref().unwrap_or("");
                let _ = writeln!(
                    xml,
                    r#"      <skipped type="pytest.xfail" message="{}">{}</skipped>"#,
                    xml_escape(message),
                    xml_escape(body),
                );
            }
            "skipped" => {
                let message = case.message.as_deref().unwrap_or("");
                let body = case
                    .trace
                    .as_deref()
                    .or(case.message.as_deref())
                    .unwrap_or("");
                let _ = writeln!(
                    xml,
                    r#"      <skipped type="pytest.skip" message="{}">{}</skipped>"#,
                    xml_escape(message),
                    xml_escape(body),
                );
            }
            _ => {}
        }

        if !system_out.is_empty() {
            let _ = writeln!(
                xml,
                "      <system-out>{}</system-out>",
                xml_escape(&system_out)
            );
        }
        if let Some(err) = stderr {
            let _ = writeln!(xml, "      <system-err>{}</system-err>", xml_escape(err));
        }
        let _ = writeln!(xml, "    </testcase>");
    }

    let _ = writeln!(xml, "  </testsuite>");
    let _ = writeln!(xml, "</testsuites>");
    xml
}

pub fn write_junit_xml(
    path: &Path,
    suite_name: &str,
    cases: &[TestCaseRecord],
    wall_ms: f64,
    timestamp_iso: &str,
) -> Result<()> {
    let xml = render_junit_xml(suite_name, cases, wall_ms, timestamp_iso);
    write_atomically(path, xml.as_bytes())
}

fn render_ctrf_json(
    tool_version: &str,
    cases: &[TestCaseRecord],
    start_epoch_ms: u64,
    stop_epoch_ms: u64,
) -> Result<Vec<u8>> {
    let mut passed = 0usize;
    let mut failed = 0usize;
    let mut skipped = 0usize;
    let mut other = 0usize;
    let mut flaky = 0usize;
    let mut tests = Vec::with_capacity(cases.len());

    for case in cases {
        let status = match case.status.as_str() {
            "passed" => {
                passed += 1;
                "passed"
            }
            "failed" | "error" => {
                failed += 1;
                "failed"
            }
            "skipped" | "xfailed" => {
                skipped += 1;
                "skipped"
            }
            _ => {
                other += 1;
                "other"
            }
        };
        if case.flaky {
            flaky += 1;
        }
        let duration = if case.duration_ms.is_finite() && case.duration_ms > 0.0 {
            case.duration_ms.round() as u64
        } else {
            0
        };
        let display_name = if !case.node_id.is_empty() {
            case.node_id.as_str()
        } else {
            case.name.as_str()
        };
        let mut obj = Map::new();
        obj.insert("name".to_string(), json!(display_name));
        obj.insert("status".to_string(), json!(status));
        obj.insert("duration".to_string(), json!(duration));
        obj.insert("filePath".to_string(), json!(case.file));
        obj.insert("retries".to_string(), json!(case.retries));
        obj.insert("flaky".to_string(), json!(case.flaky));
        if let Some(msg) = case.message.as_deref()
            && !msg.is_empty()
        {
            obj.insert("message".to_string(), json!(msg));
        }
        if let Some(trace) = case.trace.as_deref()
            && !trace.is_empty()
        {
            obj.insert("trace".to_string(), json!(trace));
        }
        tests.push(Value::Object(obj));
    }

    let doc = json!({
        "reportFormat": "CTRF",
        "specVersion": "0.0.0",
        "results": {
            "tool": {
                "name": "ryjin",
                "version": tool_version,
            },
            "summary": {
                "tests": cases.len(),
                "passed": passed,
                "failed": failed,
                "pending": 0,
                "skipped": skipped,
                "other": other,
                "flaky": flaky,
                "start": start_epoch_ms,
                "stop": stop_epoch_ms,
            },
            "tests": tests,
        },
    });
    Ok(serde_json::to_vec_pretty(&doc)?)
}

pub fn write_ctrf_json(
    path: &Path,
    tool_version: &str,
    cases: &[TestCaseRecord],
    start_epoch_ms: u64,
    stop_epoch_ms: u64,
) -> Result<()> {
    let bytes = render_ctrf_json(tool_version, cases, start_epoch_ms, stop_epoch_ms)?;
    write_atomically(path, &bytes)
}

fn split_node_id(node_id: &str) -> (String, String, String) {
    let mut parts = node_id.split("::");
    let file = parts.next().unwrap_or(node_id).to_string();
    let rest: Vec<&str> = parts.collect();
    if rest.is_empty() {
        return (file.clone(), String::new(), file);
    }
    let name = rest.last().copied().unwrap_or("").to_string();
    let module_part = file
        .strip_suffix(".py")
        .unwrap_or(&file)
        .replace(['/', '\\'], ".");
    let classname = if rest.len() > 1 {
        format!("{module_part}.{}", rest[..rest.len() - 1].join("."))
    } else {
        module_part
    };
    (file, classname, name)
}

fn first_non_empty_line(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(ToOwned::to_owned)
}

pub fn synthesize_fallback_cases(resp: &Value) -> Vec<TestCaseRecord> {
    let timed_out = resp["timed_out"].as_bool().unwrap_or(false);
    let collection_error = resp["collection_error"].as_bool().unwrap_or(false);
    let mut out = Vec::new();

    if let Some(arr) = resp["failures"].as_array() {
        for fail in arr {
            let node_id = fail["node_id"].as_str().unwrap_or("<unknown>").to_string();
            let longrepr = fail["longrepr"].as_str().unwrap_or("");
            let (file, classname, name) = split_node_id(&node_id);
            let status = match fail["status"].as_str() {
                Some("error") => "error",
                Some("failed") => "failed",
                _ if collection_error || timed_out => "error",
                _ => "failed",
            };
            let message = first_non_empty_line(longrepr);
            let trace = (!longrepr.is_empty()).then(|| longrepr.to_string());
            let duration_ms = fail["duration_ms"].as_f64().unwrap_or(0.0);
            let retries = fail["reruns"].as_u64().unwrap_or(0) as usize;
            out.push(TestCaseRecord {
                node_id,
                file,
                classname,
                name,
                status: status.to_string(),
                duration_ms,
                retries,
                flaky: false,
                message,
                trace,
                stdout: None,
                stderr: None,
                rerun_traces: Vec::new(),
            });
        }
    }

    if out.is_empty() && timed_out {
        out.push(TestCaseRecord {
            node_id: "<timeout>".to_string(),
            file: String::new(),
            classname: "ryjin".to_string(),
            name: "<timeout>".to_string(),
            status: "error".to_string(),
            duration_ms: 0.0,
            retries: 0,
            flaky: false,
            message: Some("Test run timed out".to_string()),
            trace: Some("Test run timed out before reporting individual test cases.".to_string()),
            stdout: None,
            stderr: None,
            rerun_traces: Vec::new(),
        });
    } else if out.is_empty() && collection_error {
        out.push(TestCaseRecord {
            node_id: "<collection_error>".to_string(),
            file: String::new(),
            classname: "ryjin".to_string(),
            name: "<collection_error>".to_string(),
            status: "error".to_string(),
            duration_ms: 0.0,
            retries: 0,
            flaky: false,
            message: Some("Test collection failed".to_string()),
            trace: Some("Collection failed before reporting individual test cases.".to_string()),
            stdout: None,
            stderr: None,
            rerun_traces: Vec::new(),
        });
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "ryjin_reports_test_{label}_{}_{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn format_iso8601_utc_handles_epoch_and_leap_days() {
        assert_eq!(format_iso8601_utc(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(
            format_iso8601_utc(951_782_400_123),
            "2000-02-29T00:00:00.123Z"
        );
        assert_eq!(
            format_iso8601_utc(1_709_208_345_678),
            "2024-02-29T12:05:45.678Z"
        );
    }

    #[test]
    fn junit_xml_escapes_strips_controls_and_preserves_rerun_traces() {
        let dir = temp_dir("junit");
        let out_path = dir.join("nested").join("junit.xml");
        let cases = vec![
            TestCaseRecord {
                node_id: "tests/test_a.py::test_pass".to_string(),
                file: "tests/test_a.py".to_string(),
                classname: "tests.test_a".to_string(),
                name: "test_pass".to_string(),
                status: "passed".to_string(),
                duration_ms: 12.5,
                retries: 2,
                flaky: true,
                stdout: Some("hello\u{0000}\u{000B}\u{001F} <world>".to_string()),
                stderr: Some("warn '1' & \"2\"".to_string()),
                rerun_traces: vec!["first fail".to_string(), "second fail".to_string()],
                ..Default::default()
            },
            TestCaseRecord {
                node_id: "tests/test_a.py::test_fail".to_string(),
                file: "tests/test_a.py".to_string(),
                classname: "tests.test_a".to_string(),
                name: "test_fail".to_string(),
                status: "failed".to_string(),
                duration_ms: 4.0,
                message: Some("1 < 2 & \"bad\" 'msg'".to_string()),
                trace: Some("assert 1 == 2\u{0007}\u{000C}".to_string()),
                ..Default::default()
            },
            TestCaseRecord {
                node_id: "tests/test_a.py::test_err".to_string(),
                file: "tests/test_a.py".to_string(),
                classname: "tests.test_a".to_string(),
                name: "test_err".to_string(),
                status: "error".to_string(),
                duration_ms: 1.0,
                message: Some("fixture boom".to_string()),
                trace: Some("RuntimeError: boom".to_string()),
                ..Default::default()
            },
            TestCaseRecord {
                node_id: "tests/test_a.py::test_skip".to_string(),
                file: "tests/test_a.py".to_string(),
                classname: "tests.test_a".to_string(),
                name: "test_skip".to_string(),
                status: "skipped".to_string(),
                duration_ms: 0.2,
                message: Some("not on mac".to_string()),
                ..Default::default()
            },
        ];

        write_junit_xml(
            &out_path,
            "custom-suite",
            &cases,
            17.7,
            "2024-02-29T12:05:45.678Z",
        )
        .unwrap();
        let xml = std::fs::read_to_string(&out_path).unwrap();
        assert!(xml.starts_with(r#"<?xml version="1.0" encoding="utf-8"?>"#));
        assert!(xml.contains(r#"<testsuites name="pytest tests">"#));
        assert!(xml.contains(
            r#"name="custom-suite" errors="1" failures="1" skipped="1" tests="4" time="0.018" timestamp="2024-02-29T12:05:45.678Z""#
        ));
        assert!(xml.contains(r#"<failure message="1 &lt; 2 &amp; &quot;bad&quot; &apos;msg&apos;">assert 1 == 2</failure>"#));
        assert!(xml.contains(r#"<error message="fixture boom">RuntimeError: boom</error>"#));
        assert!(
            xml.contains(
                r#"<skipped type="pytest.skip" message="not on mac">not on mac</skipped>"#
            )
        );
        assert!(xml.contains("<system-out>hello &lt;world&gt;\n[rerun #1]\nfirst fail\n[rerun #2]\nsecond fail</system-out>"));
        assert!(xml.contains("<system-err>warn &apos;1&apos; &amp; &quot;2&quot;</system-err>"));
        assert!(
            !xml.chars()
                .any(|c| matches!(c as u32, 0x00..=0x08 | 0x0B | 0x0C | 0x0E..=0x1F))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn junit_xml_emits_valid_empty_suite_for_zero_tests() {
        let dir = temp_dir("empty_junit");
        let out_path = dir.join("junit.xml");
        write_junit_xml(&out_path, "pytest", &[], 0.0, "2024-02-29T12:05:45.000Z").unwrap();
        let xml = std::fs::read_to_string(&out_path).unwrap();
        assert!(xml.contains(r#"errors="0" failures="0" skipped="0" tests="0""#));
        assert!(xml.contains("/>"));
        assert!(!xml.contains("<testcase"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ctrf_json_maps_error_to_failed_and_counts_flaky() {
        let dir = temp_dir("ctrf");
        let out_path = dir.join("reports").join("ctrf.json");
        let cases = vec![
            TestCaseRecord {
                node_id: "tests/test_a.py::test_flaky".to_string(),
                file: "tests/test_a.py".to_string(),
                classname: "tests.test_a".to_string(),
                name: "test_flaky".to_string(),
                status: "passed".to_string(),
                duration_ms: 15.6,
                retries: 1,
                flaky: true,
                ..Default::default()
            },
            TestCaseRecord {
                node_id: "tests/test_a.py::test_err".to_string(),
                file: "tests/test_a.py".to_string(),
                classname: "tests.test_a".to_string(),
                name: "test_err".to_string(),
                status: "error".to_string(),
                duration_ms: 3.2,
                message: Some("setup failed".to_string()),
                trace: Some("traceback".to_string()),
                ..Default::default()
            },
            TestCaseRecord {
                node_id: "tests/test_a.py::test_skip".to_string(),
                file: "tests/test_a.py".to_string(),
                classname: "tests.test_a".to_string(),
                name: "test_skip".to_string(),
                status: "skipped".to_string(),
                duration_ms: 0.4,
                ..Default::default()
            },
        ];

        write_ctrf_json(&out_path, "0.2.0", &cases, 1000, 1050).unwrap();
        let parsed: Value = serde_json::from_slice(&std::fs::read(&out_path).unwrap()).unwrap();
        assert_eq!(parsed["reportFormat"], "CTRF");
        assert_eq!(parsed["specVersion"], "0.0.0");
        assert_eq!(parsed["results"]["tool"]["name"], "ryjin");
        assert_eq!(parsed["results"]["tool"]["version"], "0.2.0");
        assert_eq!(parsed["results"]["summary"]["tests"], 3);
        assert_eq!(parsed["results"]["summary"]["passed"], 1);
        assert_eq!(parsed["results"]["summary"]["failed"], 1);
        assert_eq!(parsed["results"]["summary"]["pending"], 0);
        assert_eq!(parsed["results"]["summary"]["skipped"], 1);
        assert_eq!(parsed["results"]["summary"]["other"], 0);
        assert_eq!(parsed["results"]["summary"]["flaky"], 1);
        assert_eq!(parsed["results"]["summary"]["start"], 1000);
        assert_eq!(parsed["results"]["summary"]["stop"], 1050);

        let tests = parsed["results"]["tests"].as_array().unwrap();
        assert_eq!(tests[0]["status"], "passed");
        assert_eq!(tests[0]["duration"], 16);
        assert_eq!(tests[0]["filePath"], "tests/test_a.py");
        assert_eq!(tests[0]["retries"], 1);
        assert_eq!(tests[0]["flaky"], true);
        assert!(tests[0].get("message").is_none());
        assert_eq!(tests[1]["status"], "failed");
        assert_eq!(tests[1]["message"], "setup failed");
        assert_eq!(tests[1]["trace"], "traceback");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_configured_report_options_parses_config_and_cli_overrides() {
        let dir = temp_dir("cfg");
        std::fs::write(
            dir.join("pyproject.toml"),
            r#"
[tool.pytest.ini_options]
junit_suite_name = "my-project"
addopts = "--junit-xml=out/junit.xml --ctrf out/ctrf.json"
"#,
        )
        .unwrap();

        let opts = read_configured_report_options(&dir, &[]);
        assert_eq!(opts.junit_suite_name, "my-project");
        assert_eq!(opts.junitxml, Some(PathBuf::from("out/junit.xml")));
        assert_eq!(opts.ctrf, Some(PathBuf::from("out/ctrf.json")));

        let overridden = read_configured_report_options(
            &dir,
            &[
                "junit_suite_name=override-suite".to_string(),
                "addopts=--junitxml=cli.xml".to_string(),
            ],
        );
        assert_eq!(overridden.junit_suite_name, "override-suite");
        assert_eq!(overridden.junitxml, Some(PathBuf::from("cli.xml")));
        assert_eq!(overridden.ctrf, None);

        let ini_dir = temp_dir("cfg_ini");
        std::fs::write(
            ini_dir.join("setup.cfg"),
            "[tool:pytest]\njunit_suite_name = cfg-suite\naddopts =\n  --junitxml cfg.xml\n  --ctrf=cfg.json\n",
        )
        .unwrap();
        let ini_opts = read_configured_report_options(&ini_dir, &[]);
        assert_eq!(ini_opts.junit_suite_name, "cfg-suite");
        assert_eq!(ini_opts.junitxml, Some(PathBuf::from("cfg.xml")));
        assert_eq!(ini_opts.ctrf, Some(PathBuf::from("cfg.json")));

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&ini_dir);
    }

    #[test]
    fn synthesize_fallback_cases_handles_collection_error_and_timeout() {
        let resp = json!({
            "collection_error": true,
            "failures": [
                {
                    "node_id": "tests/test_bad.py::TestSuite::test_it",
                    "longrepr": "ImportError: missing\ndetails",
                    "reruns": 1,
                }
            ]
        });
        let cases = synthesize_fallback_cases(&resp);
        assert_eq!(cases.len(), 1);
        assert_eq!(cases[0].file, "tests/test_bad.py");
        assert_eq!(cases[0].classname, "tests.test_bad.TestSuite");
        assert_eq!(cases[0].name, "test_it");
        assert_eq!(cases[0].status, "error");
        assert_eq!(cases[0].message.as_deref(), Some("ImportError: missing"));
        assert_eq!(cases[0].retries, 1);

        let timeout_cases = synthesize_fallback_cases(&json!({"timed_out": true}));
        assert_eq!(timeout_cases.len(), 1);
        assert_eq!(timeout_cases[0].node_id, "<timeout>");
        assert_eq!(timeout_cases[0].status, "error");
    }

    #[test]
    fn junit_xml_and_ctrf_handle_xfailed_and_fileless_module_skip() {
        let dir = temp_dir("xfail_modskip");
        let junit_path = dir.join("junit.xml");
        let ctrf_path = dir.join("ctrf.json");
        let cases = vec![
            TestCaseRecord {
                node_id: "tests/test_a.py::test_xfail".to_string(),
                file: "tests/test_a.py".to_string(),
                classname: "tests.test_a".to_string(),
                name: "test_xfail".to_string(),
                status: "xfailed".to_string(),
                duration_ms: 0.4,
                message: Some("known bug".to_string()),
                trace: Some(String::new()),
                ..Default::default()
            },
            TestCaseRecord {
                node_id: "tests/test_mod.py".to_string(),
                file: String::new(),
                classname: String::new(),
                name: "tests.test_mod".to_string(),
                status: "skipped".to_string(),
                duration_ms: 0.1,
                message: Some("collection skipped".to_string()),
                trace: Some("missing optional dep".to_string()),
                ..Default::default()
            },
        ];

        write_junit_xml(
            &junit_path,
            "pytest",
            &cases,
            1.0,
            "2024-02-29T12:05:45.000Z",
        )
        .unwrap();
        let xml = std::fs::read_to_string(&junit_path).unwrap();
        assert!(xml.contains(r#"skipped="2" tests="2""#), "xml={xml}");
        assert!(
            xml.contains(r#"<skipped type="pytest.xfail" message="known bug"></skipped>"#),
            "xml={xml}"
        );
        assert!(
            xml.contains(r#"<testcase classname="" name="tests.test_mod" time="0.000">"#),
            "xml={xml}"
        );
        assert!(
            xml.contains(
                r#"<skipped type="pytest.skip" message="collection skipped">missing optional dep</skipped>"#
            ),
            "xml={xml}"
        );
        assert!(!xml.contains(r#"file="""#), "xml={xml}");

        write_ctrf_json(&ctrf_path, "0.3.0", &cases, 1000, 1001).unwrap();
        let parsed: Value = serde_json::from_slice(&std::fs::read(&ctrf_path).unwrap()).unwrap();
        assert_eq!(parsed["results"]["summary"]["tests"], 2);
        assert_eq!(parsed["results"]["summary"]["skipped"], 2);
        assert_eq!(parsed["results"]["tests"][0]["status"], "skipped");
        assert_eq!(parsed["results"]["tests"][1]["status"], "skipped");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
