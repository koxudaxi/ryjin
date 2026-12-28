//! Post-test coverage reporting, `.coverage` datafile emission, and threshold gates.

use anyhow::Result;
use ryjin::cli::RunConfig;
use ryjin::{cov_datafile, coverage, diff_cov, runner};
use serde_json::Value;
use std::path::Path;

#[derive(Default)]
pub struct PostRunCoverageOutcome {
    pub cov_pct_opt: Option<f64>,
    pub cov_term: String,
    pub cov_fail_under_failed: bool,
    pub diff_cov_summary: Option<diff_cov::DiffCoverageSummary>,
    pub diff_cov_fail_under_failed: bool,
}

/// Return true when `--cov-report=` explicitly suppresses all reports, no
/// coverage threshold or `--diff-cov` gate is active, and `--llm` summary
/// percentages are not needed.
pub fn should_bypass_rust_cov_ast_report(
    cov_reports: &[String],
    eff_cov_fail_under: Option<f64>,
    has_diff_cov: bool,
    llm: bool,
) -> bool {
    !cov_reports.is_empty()
        && cov_reports.iter().all(|s| s.trim().is_empty())
        && eff_cov_fail_under.is_none_or(|t| t <= 0.0)
        && !has_diff_cov
        && !llm
}

#[allow(clippy::too_many_arguments)]
pub fn run_post_test_coverage(
    root: &Path,
    cfg: &RunConfig,
    resp: &Value,
    resolved_py: &Path,
    cov_resolved: &coverage::ResolvedCovConfig,
    eff_cov_fail_under: Option<f64>,
    failed: u64,
    snapshot_conflicts: usize,
    maxfail_reached: bool,
) -> Result<PostRunCoverageOutcome> {
    let mut out = PostRunCoverageOutcome::default();
    let skip_cov_on_fail =
        cfg.no_cov_on_fail && (failed > 0 || snapshot_conflicts > 0 || maxfail_reached);
    if !cfg.cov || skip_cov_on_fail {
        return Ok(out);
    }

    let mut raw_cov = runner::extract_cov_file_lines(resp);
    if cfg.cov_append {
        coverage::load_and_merge_cov_cache(root, &mut raw_cov);
    }
    coverage::save_cov_cache(root, &raw_cov);
    let total_raw_hits: usize = raw_cov.values().map(Vec::len).sum();
    let executed = resp["executed"].as_u64().unwrap_or_else(|| {
        resp["passed"].as_u64().unwrap_or(0)
            + resp["failed"].as_u64().unwrap_or(0)
            + resp["skipped"].as_u64().unwrap_or(0)
    });
    if executed > 0 && total_raw_hits == 0 {
        eprintln!("CoverageWarning: No data was collected. (no-data-collected)");
    }
    let collected_tests = runner::extract_collected_test_files(resp);
    let raw_branches = if cfg.cov_branch {
        coverage::extract_branch_arcs_from_response(resp)
    } else {
        Default::default()
    };
    let mut eff_cov_cfg = cov_resolved.clone();
    eff_cov_cfg.branch_enabled = cfg.cov_branch;
    if let Some(obj) = resp["cov_resolved_sources"].as_object() {
        for (src, val) in obj {
            if let Some(arr) = val.as_array() {
                let paths: Vec<String> = arr
                    .iter()
                    .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                    .collect();
                if !paths.is_empty() {
                    eff_cov_cfg
                        .resolved_source_overrides
                        .insert(src.clone(), paths);
                }
            }
        }
    }
    if executed > 0 && total_raw_hits > 0 && eff_cov_cfg.sources.len() > 1 {
        let source_roots = heki_env::project_layout::detect_project_source_roots(root);
        for src in &eff_cov_cfg.sources {
            let mut single_sources = vec![src.clone()];
            if let Some(ovs) = eff_cov_cfg.resolved_source_overrides.get(src) {
                for ov in ovs {
                    if !single_sources.contains(ov) {
                        single_sources.push(ov.clone());
                    }
                }
            }
            let any_hit = raw_cov.iter().any(|(k, lines)| {
                !lines.is_empty()
                    && coverage::is_source_file_in_scope_for_root(
                        Some(root),
                        k,
                        &single_sources,
                        &source_roots,
                        &collected_tests,
                    )
            });
            if !any_hit {
                eprintln!(
                    "CoverageWarning: No data was collected for source `{src}`. (no-data-collected)"
                );
            }
        }
    }

    if should_bypass_rust_cov_ast_report(
        &cfg.cov_reports,
        eff_cov_fail_under,
        cfg.diff_cov.is_some(),
        cfg.llm,
    ) {
        let entries = coverage::build_direct_cov_file_entries(
            root,
            &eff_cov_cfg,
            &collected_tests,
            &raw_cov,
            &raw_branches,
        );
        cov_datafile::write_coverage_datafile_entries(
            root,
            Some(resolved_py),
            eff_cov_cfg.data_file.as_deref(),
            cfg.cov_append,
            eff_cov_cfg.branch_enabled,
            &entries,
            &raw_cov,
            &raw_branches,
        )?;
        return Ok(out);
    }

    let branch_rep = coverage::analyze_coverage_with_branches(
        root,
        &raw_cov,
        &raw_branches,
        &eff_cov_cfg,
        &collected_tests,
    );
    let summary = branch_rep.summary.clone();
    let eff_pct = if branch_rep.branch_enabled {
        branch_rep.combined_percent
    } else {
        summary.percent
    };
    out.cov_pct_opt = Some(eff_pct);
    out.cov_term = coverage::emit_coverage_reports_with_branches(
        root,
        &branch_rep,
        &cfg.cov_reports,
        cfg.llm,
    )?;
    cov_datafile::write_coverage_datafile(
        root,
        Some(resolved_py),
        eff_cov_cfg.data_file.as_deref(),
        cfg.cov_append,
        &branch_rep,
        &raw_cov,
        &raw_branches,
    )?;
    if let Some(threshold) = eff_cov_fail_under
        && eff_pct + f64::EPSILON < threshold
    {
        out.cov_fail_under_failed = true;
    }
    if let Some(ref base_opt) = cfg.diff_cov {
        let (label, changed_lines) = diff_cov::collect_changed_lines(root, base_opt.as_deref())?;
        let dc = diff_cov::build_diff_coverage_summary(&summary, &label, &changed_lines);
        if let Some(th) = cfg.diff_cov_fail_under
            && dc.percent + f64::EPSILON < th
        {
            out.diff_cov_fail_under_failed = true;
        }
        out.diff_cov_summary = Some(dc);
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bypass_requires_explicit_empty_cov_reports_and_no_gates() {
        let empty = vec!["".to_string()];
        let spaces = vec!["  ".to_string(), "".to_string()];
        assert!(should_bypass_rust_cov_ast_report(
            &empty, None, false, false
        ));
        assert!(should_bypass_rust_cov_ast_report(
            &spaces,
            Some(0.0),
            false,
            false
        ));
        assert!(!should_bypass_rust_cov_ast_report(&[], None, false, false));
        assert!(!should_bypass_rust_cov_ast_report(
            &["term".to_string()],
            None,
            false,
            false
        ));
        assert!(!should_bypass_rust_cov_ast_report(
            &["".to_string(), "xml".to_string()],
            None,
            false,
            false
        ));
        assert!(!should_bypass_rust_cov_ast_report(
            &empty,
            Some(80.0),
            false,
            false
        ));
        assert!(!should_bypass_rust_cov_ast_report(
            &empty, None, true, false
        ));
        assert!(!should_bypass_rust_cov_ast_report(
            &empty, None, false, true
        ));
    }
}
