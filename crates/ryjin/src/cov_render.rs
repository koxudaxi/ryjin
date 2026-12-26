//! Coverage report renderers (`term`, `term-missing`, Cobertura `xml`, `lcov`, `json`)
//! and file emitter.

use crate::coverage::{BranchCoverageSummary, CoverageSummary};
use anyhow::Result;
use rustc_hash::FxHashSet;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

pub fn format_line_ranges(lines: &[u32]) -> String {
    if lines.is_empty() {
        return String::new();
    }
    let mut parts = Vec::new();
    let mut start = lines[0];
    let mut prev = lines[0];
    for &ln in &lines[1..] {
        if ln == prev + 1 {
            prev = ln;
        } else {
            if start == prev {
                parts.push(start.to_string());
            } else {
                parts.push(format!("{start}-{prev}"));
            }
            start = ln;
            prev = ln;
        }
    }
    if start == prev {
        parts.push(start.to_string());
    } else {
        parts.push(format!("{start}-{prev}"));
    }
    parts.join(", ")
}

fn render_term_inner(
    summary: &CoverageSummary,
    branch: Option<&BranchCoverageSummary>,
    include_missing: bool,
) -> String {
    let mut out = String::new();
    let name_w = summary
        .files
        .iter()
        .map(|f| f.rel_path.len())
        .max()
        .unwrap_or(8)
        .max(8);
    let br_hdr = if branch.is_some() {
        "  Branch  BrPart"
    } else {
        ""
    };
    let miss_hdr = if include_missing { "   Missing" } else { "" };
    let _ = writeln!(
        out,
        "{:<width$}  Stmts   Miss{br_hdr}  Cover{miss_hdr}",
        "Name",
        width = name_w
    );
    let mut total_partial = 0usize;
    for f in &summary.files {
        let stmts = f.executable_lines.len();
        let miss = f.missing_lines.len();
        let (br_cols, pct) = if let Some(b) = branch {
            let (nb, bp, cb) = b
                .file_branches
                .get(&f.rel_path)
                .map(|x| (x.total_branches, x.partial_branches, x.covered_branches))
                .unwrap_or((0, 0, 0));
            total_partial += bp;
            let denom = stmts + nb;
            let p = if denom == 0 {
                100.0
            } else {
                ((f.hit_lines.len() + cb) as f64 / denom as f64) * 100.0
            };
            (format!("  {nb:>6}  {bp:>6}"), p)
        } else {
            (String::new(), f.percent)
        };
        if include_missing {
            let _ = writeln!(
                out,
                "{:<width$}  {:>5}  {:>5}{br_cols}  {:>5.1}%  {}",
                f.rel_path,
                stmts,
                miss,
                pct,
                format_line_ranges(&f.missing_lines),
                width = name_w
            );
        } else {
            let _ = writeln!(
                out,
                "{:<width$}  {:>5}  {:>5}{br_cols}  {:>5.1}%",
                f.rel_path,
                stmts,
                miss,
                pct,
                width = name_w
            );
        }
    }
    let total_miss = summary
        .total_statements
        .saturating_sub(summary.covered_statements);
    let (tot_br, tot_pct) = match branch {
        Some(b) => (
            format!("  {:>6}  {:>6}", b.total_branches, total_partial),
            b.combined_percent,
        ),
        None => (String::new(), summary.percent),
    };
    let _ = writeln!(
        out,
        "{:<width$}  {:>5}  {:>5}{tot_br}  {:>5.1}%",
        "TOTAL",
        summary.total_statements,
        total_miss,
        tot_pct,
        width = name_w
    );
    out
}

pub fn render_term_report(summary: &CoverageSummary, include_missing: bool) -> String {
    render_term_inner(summary, None, include_missing)
}

pub fn render_term_report_with_branches(
    rep: &BranchCoverageSummary,
    include_missing: bool,
) -> String {
    render_term_inner(
        &rep.summary,
        rep.branch_enabled.then_some(rep),
        include_missing,
    )
}

fn render_cobertura_inner(
    summary: &CoverageSummary,
    branch: Option<&BranchCoverageSummary>,
) -> String {
    let line_rate = if summary.total_statements == 0 {
        1.0
    } else {
        summary.covered_statements as f64 / summary.total_statements as f64
    };
    let br_attr = |cov: usize, tot: usize| {
        let rate = if tot == 0 {
            1.0
        } else {
            cov as f64 / tot as f64
        };
        (
            rate,
            format!(r#" branches-valid="{tot}" branches-covered="{cov}" branch-rate="{rate:.4}""#),
        )
    };
    let mut out = String::new();
    let _ = writeln!(out, r#"<?xml version="1.0" ?>"#);
    if let Some(b) = branch {
        let (br_rate, attrs) = br_attr(b.covered_branches, b.total_branches);
        let _ = writeln!(
            out,
            r#"<coverage version="0.3.0" lines-valid="{}" lines-covered="{}" line-rate="{:.4}"{attrs}>"#,
            summary.total_statements, summary.covered_statements, line_rate
        );
        let _ = writeln!(out, "  <packages>");
        let _ = writeln!(
            out,
            r#"    <package name="." line-rate="{:.4}" branch-rate="{:.4}">"#,
            line_rate, br_rate
        );
    } else {
        let _ = writeln!(
            out,
            r#"<coverage version="0.1.0" lines-valid="{}" lines-covered="{}" line-rate="{:.4}">"#,
            summary.total_statements, summary.covered_statements, line_rate
        );
        let _ = writeln!(out, "  <packages>");
        let _ = writeln!(
            out,
            r#"    <package name="." line-rate="{:.4}">"#,
            line_rate
        );
    }
    let _ = writeln!(out, "      <classes>");
    for f in &summary.files {
        let rate = if f.executable_lines.is_empty() {
            1.0
        } else {
            f.hit_lines.len() as f64 / f.executable_lines.len() as f64
        };
        let cls_br = branch.map_or_else(String::new, |b| {
            let f_br_rate = match b.file_branches.get(&f.rel_path) {
                Some(fb) if fb.total_branches > 0 => {
                    fb.covered_branches as f64 / fb.total_branches as f64
                }
                _ => 1.0,
            };
            format!(r#" branch-rate="{f_br_rate:.4}""#)
        });
        let hit_set: FxHashSet<u32> = f.hit_lines.iter().copied().collect();
        let _ = writeln!(
            out,
            r#"        <class name="{}" filename="{}" line-rate="{:.4}"{cls_br}>"#,
            xml_escape(&f.rel_path),
            xml_escape(&f.rel_path),
            rate
        );
        let _ = writeln!(out, "          <lines>");
        for &ln in &f.executable_lines {
            let hits = u32::from(hit_set.contains(&ln));
            let _ = writeln!(out, r#"            <line number="{ln}" hits="{hits}"/>"#);
        }
        let _ = writeln!(out, "          </lines>");
        let _ = writeln!(out, "        </class>");
    }
    let _ = writeln!(out, "      </classes>");
    let _ = writeln!(out, "    </package>");
    let _ = writeln!(out, "  </packages>");
    let _ = writeln!(out, "</coverage>");
    out
}

pub fn render_cobertura_xml(summary: &CoverageSummary) -> String {
    render_cobertura_inner(summary, None)
}

pub fn render_cobertura_xml_with_branches(rep: &BranchCoverageSummary) -> String {
    render_cobertura_inner(&rep.summary, rep.branch_enabled.then_some(rep))
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

pub fn render_lcov(summary: &CoverageSummary) -> String {
    let mut out = String::new();
    for f in &summary.files {
        let hit_set: FxHashSet<u32> = f.hit_lines.iter().copied().collect();
        let _ = writeln!(out, "TN:");
        let _ = writeln!(out, "SF:{}", f.rel_path);
        for &ln in &f.executable_lines {
            let hits = u32::from(hit_set.contains(&ln));
            let _ = writeln!(out, "DA:{ln},{hits}");
        }
        let _ = writeln!(out, "LF:{}", f.executable_lines.len());
        let _ = writeln!(out, "LH:{}", f.hit_lines.len());
        let _ = writeln!(out, "end_of_record");
    }
    out
}

fn render_json_inner(
    summary: &CoverageSummary,
    branch: Option<&BranchCoverageSummary>,
) -> Result<String> {
    let mut files_map = BTreeMap::new();
    for f in &summary.files {
        if let Some(b) = branch {
            let (nb, cb, pb, eb_list, mb_list) = b
                .file_branches
                .get(&f.rel_path)
                .map(|x| {
                    (
                        x.total_branches,
                        x.covered_branches,
                        x.partial_branches,
                        x.executed_branches.clone(),
                        x.missing_branches.clone(),
                    )
                })
                .unwrap_or((0, 0, 0, Vec::new(), Vec::new()));
            let denom = f.executable_lines.len() + nb;
            let pct = if denom == 0 {
                100.0
            } else {
                ((f.hit_lines.len() + cb) as f64 / denom as f64) * 100.0
            };
            files_map.insert(
                f.rel_path.clone(),
                serde_json::json!({
                    "executed_lines": f.hit_lines,
                    "missing_lines": f.missing_lines,
                    "excluded_lines": f.excluded_lines,
                    "executed_branches": eb_list,
                    "missing_branches": mb_list,
                    "summary": {
                        "num_statements": f.executable_lines.len(),
                        "covered_lines": f.hit_lines.len(),
                        "missing_lines": f.missing_lines.len(),
                        "excluded_lines": f.excluded_lines.len(),
                        "num_branches": nb,
                        "covered_branches": cb,
                        "num_partial_branches": pb,
                        "missing_branches": nb.saturating_sub(cb),
                        "percent_covered": (pct * 100.0).round() / 100.0,
                    }
                }),
            );
        } else {
            files_map.insert(
                f.rel_path.clone(),
                serde_json::json!({
                    "executed_lines": f.hit_lines,
                    "missing_lines": f.missing_lines,
                    "excluded_lines": f.excluded_lines,
                    "summary": {
                        "num_statements": f.executable_lines.len(),
                        "covered_lines": f.hit_lines.len(),
                        "missing_lines": f.missing_lines.len(),
                        "excluded_lines": f.excluded_lines.len(),
                        "percent_covered": (f.percent * 100.0).round() / 100.0,
                    }
                }),
            );
        }
    }
    let payload = if let Some(b) = branch {
        serde_json::json!({
            "meta": { "format": 1, "version": "0.3.0", "branch_coverage": true },
            "totals": {
                "num_statements": summary.total_statements,
                "covered_lines": summary.covered_statements,
                "missing_lines": summary.total_statements.saturating_sub(summary.covered_statements),
                "excluded_lines": summary.total_excluded,
                "num_branches": b.total_branches,
                "covered_branches": b.covered_branches,
                "num_partial_branches": b.total_partial_branches,
                "missing_branches": b.total_branches.saturating_sub(b.covered_branches),
                "percent_covered": (b.combined_percent * 100.0).round() / 100.0,
            },
            "files": files_map,
        })
    } else {
        serde_json::json!({
            "meta": { "format": 1, "version": "0.1.0" },
            "totals": {
                "num_statements": summary.total_statements,
                "covered_lines": summary.covered_statements,
                "missing_lines": summary.total_statements.saturating_sub(summary.covered_statements),
                "excluded_lines": summary.total_excluded,
                "percent_covered": (summary.percent * 100.0).round() / 100.0,
            },
            "files": files_map,
        })
    };
    Ok(serde_json::to_string_pretty(&payload)?)
}

pub fn render_json_report(summary: &CoverageSummary) -> Result<String> {
    render_json_inner(summary, None)
}

pub fn render_json_report_with_branches(rep: &BranchCoverageSummary) -> Result<String> {
    render_json_inner(&rep.summary, rep.branch_enabled.then_some(rep))
}

fn emit_reports_inner(
    root: &Path,
    summary: &CoverageSummary,
    branch: Option<&BranchCoverageSummary>,
    specs: &[String],
    suppress_term: bool,
) -> Result<String> {
    let mut term_out = String::new();
    let effective_specs: Vec<String> = if specs.is_empty() {
        vec!["term".to_string()]
    } else {
        specs.to_vec()
    };
    for spec in effective_specs {
        let (kind, target) = match spec.split_once(':') {
            Some((k, p)) => (k.trim(), Some(p.trim())),
            None => (spec.trim(), None),
        };
        let resolve_dest = |default_name: &str| {
            let rel = target.unwrap_or(default_name);
            if Path::new(rel).is_absolute() {
                Path::new(rel).to_path_buf()
            } else {
                root.join(rel)
            }
        };
        match kind {
            "term" if !suppress_term => {
                term_out.push_str(&render_term_inner(summary, branch, false));
            }
            "term-missing" if !suppress_term => {
                term_out.push_str(&render_term_inner(summary, branch, true));
            }
            "xml" => {
                let dest = resolve_dest("coverage.xml");
                if let Some(p) = dest.parent() {
                    std::fs::create_dir_all(p)?;
                }
                std::fs::write(&dest, render_cobertura_inner(summary, branch))?;
            }
            "lcov" => {
                let dest = resolve_dest("coverage.lcov");
                if let Some(p) = dest.parent() {
                    std::fs::create_dir_all(p)?;
                }
                std::fs::write(&dest, render_lcov(summary))?;
            }
            "json" => {
                let dest = resolve_dest("coverage.json");
                if let Some(p) = dest.parent() {
                    std::fs::create_dir_all(p)?;
                }
                std::fs::write(&dest, render_json_inner(summary, branch)?)?;
            }
            _ => {}
        }
    }
    Ok(term_out)
}

/// Emit requested `--cov-report` outputs (writing files for `xml`, `lcov`, `json` and returning
/// any terminal report string to display).
pub fn emit_coverage_reports(
    root: &Path,
    summary: &CoverageSummary,
    specs: &[String],
    suppress_term: bool,
) -> Result<String> {
    emit_reports_inner(root, summary, None, specs, suppress_term)
}

pub fn emit_coverage_reports_with_branches(
    root: &Path,
    rep: &BranchCoverageSummary,
    specs: &[String],
    suppress_term: bool,
) -> Result<String> {
    emit_reports_inner(
        root,
        &rep.summary,
        rep.branch_enabled.then_some(rep),
        specs,
        suppress_term,
    )
}
