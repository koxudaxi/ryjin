//! Branch-coverage passthrough execution via `pytest-cov` with constraint validation,
//! safe argument normalization, `--diff-cov` enforcement, and structured `--llm` output.

use crate::cli::cli_addopts::usage_err;
use crate::cli::{self, RunConfig};
use crate::cov_config::{self, ResolvedCovConfig};
use crate::coverage;
use crate::daemon;
use crate::diff_cov;
use crate::reports;
use anyhow::{Result, bail};
use rustc_hash::{FxHashMap, FxHashSet};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::time::Instant;

struct JUnitFailureItem {
    node_id: String,
    stage: &'static str,
    exc_type: String,
    message: String,
}

struct JUnitSummary {
    passed: u64,
    failed: u64,
    skipped: u64,
    failures: Vec<JUnitFailureItem>,
}

fn unescape_xml_attr(s: &str) -> String {
    s.replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

fn extract_xml_attr(tag: &str, name: &str) -> Option<String> {
    let needle = format!("{name}=\"");
    let mut search_from = 0usize;
    while let Some(rel) = tag[search_from..].find(&needle) {
        let pos = search_from + rel;
        let boundary_ok = pos > 0
            && tag[..pos]
                .chars()
                .next_back()
                .is_some_and(|c| matches!(c, ' ' | '\t' | '\n' | '\r'));
        if boundary_ok {
            let rest = &tag[pos + needle.len()..];
            let end = rest.find('"')?;
            return Some(unescape_xml_attr(&rest[..end]));
        }
        search_from = pos + 1;
    }
    None
}

fn parse_junit_xml_summary(xml: &str) -> Option<JUnitSummary> {
    let mut tests_total = 0u64;
    let mut failures_total = 0u64;
    let mut errors_total = 0u64;
    let mut skipped_total = 0u64;
    let mut saw_suite = false;
    let mut failures = Vec::new();

    let mut pos = 0usize;
    while let Some(rel) = xml[pos..].find("<testsuite") {
        let start = pos + rel;
        let Some(after_char) = xml[start + 10..].chars().next() else {
            break;
        };
        if !matches!(after_char, ' ' | '\t' | '\n' | '\r' | '>') {
            pos = start + 10;
            continue;
        }
        let Some(end_rel) = xml[start..].find('>') else {
            break;
        };
        let tag = &xml[start..start + end_rel + 1];
        saw_suite = true;
        tests_total += extract_xml_attr(tag, "tests")
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0);
        failures_total += extract_xml_attr(tag, "failures")
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0);
        errors_total += extract_xml_attr(tag, "errors")
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0);
        skipped_total += extract_xml_attr(tag, "skipped")
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0);
        pos = start + end_rel + 1;
    }

    let mut tc_pos = 0usize;
    while let Some(rel) = xml[tc_pos..].find("<testcase") {
        let start = tc_pos + rel;
        let Some(end_rel) = xml[start..].find('>') else {
            break;
        };
        let open_tag = &xml[start..start + end_rel + 1];
        tc_pos = start + end_rel + 1;
        if open_tag.ends_with("/>") {
            continue;
        }
        let Some(close_rel) = xml[tc_pos..].find("</testcase>") else {
            break;
        };
        let body = &xml[tc_pos..tc_pos + close_rel];
        tc_pos += close_rel + "</testcase>".len();
        let classname = extract_xml_attr(open_tag, "classname").unwrap_or_default();
        let name = extract_xml_attr(open_tag, "name").unwrap_or_default();
        let node_id = if classname.is_empty() {
            name
        } else {
            format!("{classname}::{name}")
        };
        for (tag_name, stage) in [("failure", "call"), ("error", "setup")] {
            let open_needle = format!("<{tag_name}");
            if let Some(frel) = body.find(&open_needle) {
                let fstart = frel;
                let fend = body[fstart..].find('>').map(|d| fstart + d + 1);
                let (ftag, ftext) = match fend {
                    Some(e) => (
                        &body[fstart..e],
                        body[e..]
                            .split(&format!("</{tag_name}>"))
                            .next()
                            .unwrap_or(""),
                    ),
                    None => (&body[fstart..], ""),
                };
                let exc_type = extract_xml_attr(ftag, "type")
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| {
                        if stage == "setup" {
                            "Error".to_string()
                        } else {
                            "AssertionError".to_string()
                        }
                    });
                let msg = extract_xml_attr(ftag, "message")
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| unescape_xml_attr(ftext.trim()));
                failures.push(JUnitFailureItem {
                    node_id: node_id.clone(),
                    stage,
                    exc_type,
                    message: msg.chars().take(480).collect(),
                });
            }
        }
    }

    if !saw_suite {
        return None;
    }
    let failed = failures_total + errors_total;
    let passed = tests_total.saturating_sub(failed + skipped_total);
    Some(JUnitSummary {
        passed,
        failed,
        skipped: skipped_total,
        failures,
    })
}

fn sanitize_branch_pytest_args(
    raw_pytest_args: &[String],
    strip_xdist: bool,
) -> (Vec<String>, bool, bool, bool) {
    let mut out = Vec::with_capacity(raw_pytest_args.len() + 4);
    let mut after_dd = false;
    let mut has_cov_report = false;
    let mut has_cov_config = false;
    let mut has_junitxml = false;
    let mut seen_cov_source = false;
    let mut i = 0usize;
    while i < raw_pytest_args.len() {
        let arg = raw_pytest_args[i].as_str();
        if !after_dd && arg == "--" {
            after_dd = true;
            out.push(raw_pytest_args[i].clone());
            i += 1;
            continue;
        }
        if !after_dd {
            // Strip `--cov [<SOURCE>]` and `--cov=<v>` so normalized `--cov=...` sources take effect
            // without pytest-cov consuming positional test paths.
            if arg == "--cov" {
                if crate::cli_flags::cov_next_token_is_source(raw_pytest_args, i, seen_cov_source) {
                    seen_cov_source = true;
                    i += 2;
                } else {
                    i += 1;
                }
                continue;
            }
            if let Some(v) = arg.strip_prefix("--cov=") {
                if !v.is_empty() {
                    seen_cov_source = true;
                }
                i += 1;
                continue;
            }
            if strip_xdist {
                if matches!(
                    arg,
                    "-n" | "--workers" | "--numprocesses" | "--dist" | "--maxprocesses"
                ) {
                    i += if i + 1 < raw_pytest_args.len() { 2 } else { 1 };
                    continue;
                }
                if arg.starts_with("-n=")
                    || arg.starts_with("--workers=")
                    || arg.starts_with("--numprocesses=")
                    || arg.starts_with("--dist=")
                    || arg.starts_with("--maxprocesses=")
                    || (arg.starts_with("-n")
                        && arg.len() > 2
                        && (arg[2..].bytes().all(|b| b.is_ascii_digit())
                            || matches!(&arg[2..], "auto" | "logical")))
                {
                    i += 1;
                    continue;
                }
            } else if arg == "--workers" && i + 1 < raw_pytest_args.len() {
                out.push("-n".to_string());
                out.push(raw_pytest_args[i + 1].clone());
                i += 2;
                continue;
            } else if let Some(v) = arg.strip_prefix("--workers=") {
                out.push(format!("-n={v}"));
                i += 1;
                continue;
            }
            if arg == "--cov-report" || arg.starts_with("--cov-report=") {
                has_cov_report = true;
            } else if arg == "--cov-config" || arg.starts_with("--cov-config=") {
                has_cov_config = true;
            } else if arg == "--junitxml"
                || arg == "--junit-xml"
                || arg.starts_with("--junitxml=")
                || arg.starts_with("--junit-xml=")
            {
                has_junitxml = true;
            }
        }
        out.push(raw_pytest_args[i].clone());
        i += 1;
    }
    (out, has_cov_report, has_cov_config, has_junitxml)
}

fn find_junitxml_arg(args: &[String]) -> Option<PathBuf> {
    let mut i = 0usize;
    while i < args.len() {
        let a = args[i].as_str();
        if a == "--" {
            break;
        }
        if matches!(a, "--junitxml" | "--junit-xml") && i + 1 < args.len() {
            return Some(PathBuf::from(&args[i + 1]));
        }
        if let Some(v) = a
            .strip_prefix("--junitxml=")
            .or_else(|| a.strip_prefix("--junit-xml="))
        {
            return Some(PathBuf::from(v));
        }
        i += 1;
    }
    None
}

fn insert_before_double_dash(args: &mut Vec<String>, extra: String) {
    let pos = args.iter().position(|a| a == "--").unwrap_or(args.len());
    args.insert(pos, extra);
}

/// Run `pytest-cov` branch coverage passthrough while enforcing native constraints.
#[allow(dead_code)]
pub fn run_branch_coverage_passthrough(
    root: &Path,
    cfg: &RunConfig,
    raw_args: &[String],
    cov_resolved: &ResolvedCovConfig,
    t_wall: Instant,
) -> Result<()> {
    let (_root_override, python, jb_runner_script, raw_pytest_args) =
        cli::strip_ryjin_flags_for_passthrough(raw_args);
    let py = cfg.python.as_deref().or(python.as_deref());

    if cfg.expect_red {
        return Err(usage_err(
            "--expect-red cannot be combined with branch coverage passthrough",
        ));
    }
    if cfg.shard.is_some() {
        return Err(usage_err(
            "--shard/--splits/--group cannot be combined with branch coverage passthrough",
        ));
    }
    if cfg.affected_from_git || !cfg.affected.is_empty() {
        return Err(usage_err(
            "--affected cannot be combined with branch coverage passthrough",
        ));
    }
    if cfg.timeout_sec.is_some() {
        return Err(usage_err(
            "--timeout cannot be combined with branch coverage passthrough",
        ));
    }
    if cfg.ctrf.is_some() {
        return Err(usage_err(
            "--ctrf cannot be combined with branch coverage passthrough",
        ));
    }
    if !cov_config::python_has_pytest_cov(root, py) {
        bail!(
            "branch coverage (`branch = true`) requires `pytest-cov` in the target Python environment; install `pytest-cov` or pass `--cov-config=/dev/null`"
        );
    }

    eprintln!("ryjin: passthrough to pytest (reason: branch coverage config)");

    let has_xdist = cov_config::python_has_module(root, py, "xdist");
    let strip_xdist = !has_xdist || cfg.workers <= 1;
    let (sanitized, has_cov_report, has_cov_config, has_junitxml) =
        sanitize_branch_pytest_args(&raw_pytest_args, strip_xdist);

    let mut pytest_args: Vec<String> = Vec::with_capacity(sanitized.len() + 10);
    if cov_resolved.sources.is_empty() {
        if cov_resolved.run_include.is_empty() {
            pytest_args.push("--cov=.".to_string());
        } else {
            // Preserve `[run] include` when no explicit `source` is configured.
            pytest_args.push("--cov".to_string());
        }
    } else {
        for s in &cov_resolved.sources {
            pytest_args.push(format!("--cov={s}"));
        }
    }
    pytest_args.push("--cov-branch".to_string());
    if !has_cov_config && let Some(ref cc) = cfg.cov_config {
        pytest_args.push(format!("--cov-config={}", cc.display()));
    }
    if cfg.cov_fail_under.is_some()
        && !sanitized
            .iter()
            .any(|a| a == "--cov-fail-under" || a.starts_with("--cov-fail-under="))
        && let Some(pct) = cfg.cov_fail_under
    {
        pytest_args.push(format!("--cov-fail-under={pct}"));
    }
    pytest_args.extend(sanitized);

    let want_diff_cov = cfg.diff_cov.is_some() || cfg.diff_cov_fail_under.is_some();
    let tmp_cov_json = want_diff_cov.then(|| {
        std::env::temp_dir().join(format!(
            "ryjin_branch_cov_{}_{}.json",
            std::process::id(),
            reports::current_epoch_ms()
        ))
    });
    if let Some(ref jp) = tmp_cov_json {
        if !has_cov_report {
            insert_before_double_dash(&mut pytest_args, "--cov-report=term".to_string());
        }
        insert_before_double_dash(
            &mut pytest_args,
            format!("--cov-report=json:{}", jp.display()),
        );
    }

    let configured_junit = find_junitxml_arg(&pytest_args).or_else(|| cfg.junitxml.clone());
    let tmp_junit_xml = (cfg.llm && !has_junitxml && configured_junit.is_none()).then(|| {
        std::env::temp_dir().join(format!(
            "ryjin_branch_junit_{}_{}.xml",
            std::process::id(),
            reports::current_epoch_ms()
        ))
    });
    if let Some(ref xp) = tmp_junit_xml {
        insert_before_double_dash(&mut pytest_args, format!("--junitxml={}", xp.display()));
    }
    let junit_read_path = tmp_junit_xml
        .clone()
        .or_else(|| configured_junit.map(|p| if p.is_absolute() { p } else { root.join(p) }));

    let (exit_code, captured_out) = if cfg.llm {
        let resolved_py = daemon::resolve_python(root, py);
        let mut cmd = std::process::Command::new(&resolved_py);
        daemon::configure_python_child_env(&mut cmd, &resolved_py);
        cmd.current_dir(root);
        if let Some(script) = jb_runner_script.as_deref() {
            cmd.arg(script).args(&pytest_args);
        } else {
            cmd.args(["-m", "pytest"]).args(&pytest_args);
        }
        let out = cmd.output()?;
        let mut combined = String::from_utf8_lossy(&out.stdout).into_owned();
        if !out.stderr.is_empty() {
            combined.push('\n');
            combined.push_str(&String::from_utf8_lossy(&out.stderr));
        }
        (out.status.code().unwrap_or(1), Some(combined))
    } else {
        let status =
            daemon::run_passthrough_pytest(root, py, &pytest_args, jb_runner_script.as_deref())?;
        (status.code().unwrap_or(1), None)
    };

    let mut dc_opt = None;
    let mut dc_failed = false;
    if let Some(ref jp) = tmp_cov_json {
        if exit_code != 0 {
            let _ = std::fs::remove_file(jp);
        } else {
            let parsed_res = coverage::parse_coverage_py_json_lines(root, jp);
            let _ = std::fs::remove_file(jp);
            let raw_cov = parsed_res.map_err(|e| {
                anyhow::anyhow!(
                    "branch coverage passthrough did not produce coverage data required for --diff-cov: {e}"
                )
            })?;
            let summary = coverage::analyze_coverage_with_branches(
                root,
                &raw_cov,
                &FxHashMap::default(),
                cov_resolved,
                &FxHashSet::default(),
            )
            .summary;
            let base_opt = cfg.diff_cov.as_ref().and_then(|o| o.as_deref());
            let (label, changed_lines) = diff_cov::collect_changed_lines(root, base_opt)?;
            let dc = diff_cov::build_diff_coverage_summary(&summary, &label, &changed_lines);
            dc_failed = cfg
                .diff_cov_fail_under
                .is_some_and(|th| dc.percent + f64::EPSILON < th);
            dc_opt = Some(dc);
        }
    }

    if let Some(ref xp_path) = junit_read_path {
        if cfg.llm {
            let parsed = std::fs::read_to_string(xp_path)
                .ok()
                .and_then(|xml| parse_junit_xml_summary(&xml));
            if tmp_junit_xml.is_some() {
                let _ = std::fs::remove_file(xp_path);
            }
            let wall_ms = t_wall.elapsed().as_secs_f64() * 1000.0;
            let (passed, failed, skipped) = if let Some(js) = parsed {
                for f in js.failures {
                    println!(
                        "{}",
                        json!({
                            "t": "fail",
                            "id": f.node_id,
                            "stage": f.stage,
                            "exc_type": f.exc_type,
                            "hit_project_code": false,
                            "msg": f.message,
                        })
                    );
                }
                (js.passed, js.failed, js.skipped)
            } else {
                let diag = captured_out
                    .as_deref()
                    .unwrap_or("")
                    .trim()
                    .chars()
                    .take(480)
                    .collect::<String>();
                if exit_code != 0 {
                    println!(
                        "{}",
                        json!({
                            "t": "fail",
                            "id": "<passthrough>",
                            "stage": "collect",
                            "exc_type": "PytestError",
                            "hit_project_code": false,
                            "msg": diag,
                        })
                    );
                    (0, 1, 0)
                } else {
                    (0, 0, 0)
                }
            };
            let executed = passed + failed + skipped;
            let status = if exit_code == 5 || (executed == 0 && exit_code == 0) {
                "no_matching_tests"
            } else if failed > 0 || exit_code != 0 || dc_failed {
                "failed"
            } else {
                "passed"
            };
            let resolved_py = daemon::resolve_python(root, py);
            let mut out = json!({
                "t": "summary",
                "status": status,
                "execution_mode": "passthrough",
                "backend": "pytest-passthrough",
                "python": resolved_py.to_string_lossy(),
                "collected": executed,
                "selected": executed,
                "executed": executed,
                "passed": passed,
                "failed": failed,
                "skipped": skipped,
                "fallback_reason": "branch coverage config",
                "wall_ms": (wall_ms * 100.0).round() / 100.0,
            });
            if exit_code != 0 && failed == 0 {
                out["cov_fail_under_failed"] = json!(true);
            }
            if let Some(ref dc) = dc_opt {
                diff_cov::attach_llm_fields(&mut out, dc, dc_failed);
            }
            println!("{out}");
        }
    } else if let Some(ref dc) = dc_opt {
        print!("{}", diff_cov::format_diff_cov_term(dc));
    }

    if exit_code != 0 {
        std::process::exit(exit_code);
    }
    if dc_failed {
        std::process::exit(1);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn junit_xml_parser_matches_whole_name_attribute() {
        let xml = r#"<testsuites><testsuite tests="1" failures="1" errors="0" skipped="0">
            <testcase classname="tests.test_app" name="test_real_case">
                <failure type="AssertionError" message="boom">trace</failure>
            </testcase>
        </testsuite></testsuites>"#;
        let parsed = parse_junit_xml_summary(xml).unwrap();
        assert_eq!(parsed.failed, 1);
        assert_eq!(parsed.failures.len(), 1);
        assert_eq!(parsed.failures[0].node_id, "tests.test_app::test_real_case");
    }

    #[test]
    fn sanitize_normalizes_workers_and_inserts_before_double_dash() {
        let raw: Vec<String> = ["--workers", "2", "--", "tests/test_a.py"]
            .into_iter()
            .map(str::to_string)
            .collect();
        let (mut kept, _, _, _) = sanitize_branch_pytest_args(&raw, false);
        assert_eq!(kept, vec!["-n", "2", "--", "tests/test_a.py"]);
        insert_before_double_dash(&mut kept, "--cov-report=json:out.json".to_string());
        assert_eq!(
            kept,
            vec![
                "-n",
                "2",
                "--cov-report=json:out.json",
                "--",
                "tests/test_a.py"
            ]
        );
        let (stripped, _, _, _) = sanitize_branch_pytest_args(&raw, true);
        assert_eq!(stripped, vec!["--", "tests/test_a.py"]);
    }

    #[test]
    fn sanitize_strips_space_separated_cov_sources_but_preserves_test_targets() {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();
        let (dcg_out, _, _, _) = sanitize_branch_pytest_args(
            &s(&[
                "--cov",
                "datamodel_code_generator",
                "--cov",
                "tests",
                "--cov",
                "scripts.ci_coverage",
                "--cov",
                "scripts.select_ci_test_shard",
                "tests/test_main.py",
            ]),
            false,
        );
        assert_eq!(dcg_out, vec!["tests/test_main.py"]);

        let (bare_out, _, _, _) = sanitize_branch_pytest_args(&s(&["--cov", "tests/"]), false);
        assert_eq!(bare_out, vec!["tests/"]);

        let (mixed_out, _, _, _) =
            sanitize_branch_pytest_args(&s(&["--cov", "tests", "tests/a.py"]), false);
        assert_eq!(mixed_out, vec!["tests/a.py"]);
    }
}
