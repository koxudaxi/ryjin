//! Line-level diff coverage computed from `git diff -U0` hunks intersected with
//! `coverage::CoverageSummary` executable lines.

use crate::coverage::CoverageSummary;
use anyhow::{Result, bail};
use rustc_hash::{FxHashMap, FxHashSet};
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;
use std::process::Command;

#[derive(Debug, Clone)]
pub enum ChangedLines {
    All,
    Lines(FxHashSet<u32>),
}

#[derive(Debug, Clone, Serialize)]
pub struct DiffFileCoverage {
    pub rel_path: String,
    pub changed_executable_lines: Vec<u32>,
    pub covered_lines: Vec<u32>,
    pub missing_lines: Vec<u32>,
    pub percent: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct DiffCoverageSummary {
    pub base_label: String,
    pub total_changed_lines: usize,
    pub covered_changed_lines: usize,
    pub percent: f64,
    pub files: Vec<DiffFileCoverage>,
}

fn parse_hunk_new_range(header: &str) -> Option<(u32, u32)> {
    let plus_pos = header.find('+')?;
    let after_plus = &header[plus_pos + 1..];
    let range_tok = after_plus.split_whitespace().next()?;
    let (start_s, count_s) = match range_tok.split_once(',') {
        Some((s, c)) => (s, Some(c)),
        None => (range_tok, None),
    };
    let start: u32 = start_s.parse().ok()?;
    let count: u32 = match count_s {
        Some(c) => c.parse().ok()?,
        None => 1,
    };
    Some((start, count))
}

fn unquote_git_path(raw: &str) -> String {
    let bytes = raw.as_bytes();
    if bytes.len() < 2 || bytes[0] != b'"' || bytes[bytes.len() - 1] != b'"' {
        return raw.to_string();
    }
    let inner = &bytes[1..bytes.len() - 1];
    let mut out = Vec::with_capacity(inner.len());
    let mut i = 0;
    while i < inner.len() {
        if inner[i] == b'\\' && i + 1 < inner.len() {
            let nxt = inner[i + 1];
            match nxt {
                b'\\' => {
                    out.push(b'\\');
                    i += 2;
                }
                b'"' => {
                    out.push(b'"');
                    i += 2;
                }
                b'n' => {
                    out.push(b'\n');
                    i += 2;
                }
                b't' => {
                    out.push(b'\t');
                    i += 2;
                }
                b'r' => {
                    out.push(b'\r');
                    i += 2;
                }
                b'a' => {
                    out.push(0x07);
                    i += 2;
                }
                b'b' => {
                    out.push(0x08);
                    i += 2;
                }
                b'f' => {
                    out.push(0x0c);
                    i += 2;
                }
                b'v' => {
                    out.push(0x0b);
                    i += 2;
                }
                b'0'..=b'7'
                    if i + 3 < inner.len()
                        && (b'0'..=b'7').contains(&inner[i + 2])
                        && (b'0'..=b'7').contains(&inner[i + 3]) =>
                {
                    let val =
                        ((nxt - b'0') << 6) | ((inner[i + 2] - b'0') << 3) | (inner[i + 3] - b'0');
                    out.push(val);
                    i += 4;
                }
                other => {
                    out.push(other);
                    i += 2;
                }
            }
        } else {
            out.push(inner[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn parse_unified_diff_lines(diff_text: &str) -> FxHashMap<String, FxHashSet<u32>> {
    let mut out: FxHashMap<String, FxHashSet<u32>> = FxHashMap::default();
    let mut current_file: Option<String> = None;

    for line in diff_text.lines() {
        if let Some(rest) = line.strip_prefix("+++ ") {
            let trimmed = rest.split('\t').next().unwrap_or(rest).trim();
            if trimmed == "/dev/null" {
                current_file = None;
            } else {
                let unquoted = unquote_git_path(trimmed);
                let rel = unquoted
                    .strip_prefix("b/")
                    .unwrap_or(&unquoted)
                    .replace('\\', "/");
                current_file = rel.ends_with(".py").then_some(rel);
            }
            continue;
        }
        if line.starts_with("@@ ")
            && let Some(ref rel) = current_file
            && let Some((start, count)) = parse_hunk_new_range(line)
            && count > 0
        {
            let entry = out.entry(rel.clone()).or_default();
            for offset in 0..count {
                entry.insert(start.saturating_add(offset));
            }
        }
    }
    out
}

fn run_git_checked(root: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .args([
            "-c",
            "core.quotepath=false",
            "-c",
            "diff.mnemonicPrefix=false",
            "-c",
            "diff.noprefix=false",
            "-c",
            "diff.srcPrefix=a/",
            "-c",
            "diff.dstPrefix=b/",
        ])
        .args(args)
        .current_dir(root)
        .output()
        .map_err(|err| {
            anyhow::anyhow!(
                "failed to execute `git {}` in {}: {err}",
                args.join(" "),
                root.display()
            )
        })?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!(
            "`git {}` failed in {}: {}",
            args.join(" "),
            root.display(),
            stderr.trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn run_git_text(root: &Path, args: &[&str]) -> Option<String> {
    run_git_checked(root, args).ok()
}

fn git_show_prefix(root: &Path) -> Result<String> {
    let raw = run_git_checked(root, &["rev-parse", "--show-prefix"])?;
    let norm = raw.trim().replace('\\', "/");
    Ok(if norm.is_empty() || norm.ends_with('/') {
        norm
    } else {
        format!("{norm}/")
    })
}

fn strip_repo_prefix(rel: String, prefix: &str) -> Option<String> {
    if prefix.is_empty() {
        return Some(rel);
    }
    rel.strip_prefix(prefix)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn diff_lines_for_prefix(diff_txt: &str, prefix: &str) -> FxHashMap<String, ChangedLines> {
    parse_unified_diff_lines(diff_txt)
        .into_iter()
        .filter_map(|(k, v)| strip_repo_prefix(k, prefix).map(|nk| (nk, ChangedLines::Lines(v))))
        .collect()
}

fn merge_changed_lines(
    dst: &mut FxHashMap<String, ChangedLines>,
    src: FxHashMap<String, ChangedLines>,
) {
    for (k, v) in src {
        match (dst.get_mut(&k), v) {
            (Some(ChangedLines::Lines(existing)), ChangedLines::Lines(add)) => {
                existing.extend(add);
            }
            (Some(ChangedLines::All), _) => {}
            (_, new_val) => {
                dst.insert(k, new_val);
            }
        }
    }
}

fn list_untracked_python_files(root: &Path, prefix: &str) -> Result<Vec<String>> {
    let out = Command::new("git")
        .args([
            "-c",
            "core.quotepath=false",
            "ls-files",
            "-z",
            "--full-name",
            "--others",
            "--exclude-standard",
        ])
        .current_dir(root)
        .output()
        .map_err(|err| anyhow::anyhow!("failed to execute `git ls-files`: {err}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!(
            "`git ls-files` failed in {}: {}",
            root.display(),
            stderr.trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .split('\0')
        .filter(|s| !s.is_empty() && s.ends_with(".py"))
        .filter_map(|s| strip_repo_prefix(s.replace('\\', "/"), prefix))
        .collect())
}

pub fn collect_changed_lines(
    root: &Path,
    base_ref: Option<&str>,
) -> Result<(String, FxHashMap<String, ChangedLines>)> {
    let prefix = git_show_prefix(root)?;
    if let Some(ref_str) = base_ref {
        let diff_txt = run_git_checked(
            root,
            &["diff", "-U0", "--no-color", "--no-ext-diff", ref_str, "--"],
        )?;
        return Ok((
            ref_str.to_string(),
            diff_lines_for_prefix(&diff_txt, &prefix),
        ));
    }

    let has_head = Command::new("git")
        .args(["rev-parse", "--verify", "--quiet", "HEAD"])
        .current_dir(root)
        .output()
        .is_ok_and(|o| o.status.success());

    let mut label = if has_head {
        "HEAD".to_string()
    } else {
        "working tree".to_string()
    };
    let mut map = if has_head {
        let diff_txt = run_git_checked(
            root,
            &["diff", "-U0", "--no-color", "--no-ext-diff", "HEAD", "--"],
        )?;
        diff_lines_for_prefix(&diff_txt, &prefix)
    } else {
        let wt_diff = run_git_checked(root, &["diff", "-U0", "--no-color", "--no-ext-diff", "--"])?;
        let staged_diff = run_git_checked(
            root,
            &[
                "diff",
                "--cached",
                "-U0",
                "--no-color",
                "--no-ext-diff",
                "--",
            ],
        )?;
        let mut combined = diff_lines_for_prefix(&wt_diff, &prefix);
        merge_changed_lines(&mut combined, diff_lines_for_prefix(&staged_diff, &prefix));
        combined
    };

    for rel in list_untracked_python_files(root, &prefix)? {
        map.insert(rel, ChangedLines::All);
    }

    // Only fall back to the default branch merge-base when the working tree is genuinely clean.
    if has_head
        && map.is_empty()
        && run_git_checked(
            root,
            &[
                "status",
                "--porcelain",
                "--untracked-files=normal",
                "--",
                ".",
            ],
        )?
        .trim()
        .is_empty()
    {
        for cand in ["origin/main", "main"] {
            if let Some(mb_out) = run_git_text(root, &["merge-base", cand, "HEAD"]) {
                let mb = mb_out.trim();
                let head_sha = run_git_checked(root, &["rev-parse", "HEAD"])?
                    .trim()
                    .to_string();
                if !mb.is_empty() && mb != head_sha {
                    let mb_diff = run_git_checked(
                        root,
                        &["diff", "-U0", "--no-color", "--no-ext-diff", mb, "--"],
                    )?;
                    map = diff_lines_for_prefix(&mb_diff, &prefix);
                    label = format!("{cand}...HEAD");
                    break;
                }
            }
        }
    }

    Ok((label, map))
}

pub fn build_diff_coverage_summary(
    cov: &CoverageSummary,
    base_label: &str,
    changed: &FxHashMap<String, ChangedLines>,
) -> DiffCoverageSummary {
    let mut files = Vec::new();
    let mut total = 0usize;
    let mut covered = 0usize;

    for f in &cov.files {
        let Some(spec) = changed.get(&f.rel_path) else {
            continue;
        };
        let hit_set: FxHashSet<u32> = f.hit_lines.iter().copied().collect();
        let mut changed_exec = Vec::new();
        let mut cov_lines = Vec::new();
        let mut miss_lines = Vec::new();
        for &ln in &f.executable_lines {
            let is_changed = match spec {
                ChangedLines::All => true,
                ChangedLines::Lines(set) => set.contains(&ln),
            };
            if !is_changed {
                continue;
            }
            changed_exec.push(ln);
            if hit_set.contains(&ln) {
                cov_lines.push(ln);
            } else {
                miss_lines.push(ln);
            }
        }
        if changed_exec.is_empty() {
            continue;
        }
        let pct = (cov_lines.len() as f64 / changed_exec.len() as f64) * 100.0;
        total += changed_exec.len();
        covered += cov_lines.len();
        files.push(DiffFileCoverage {
            rel_path: f.rel_path.clone(),
            changed_executable_lines: changed_exec,
            covered_lines: cov_lines,
            missing_lines: miss_lines,
            percent: pct,
        });
    }

    let percent = if total == 0 {
        100.0
    } else {
        (covered as f64 / total as f64) * 100.0
    };
    DiffCoverageSummary {
        base_label: base_label.to_string(),
        total_changed_lines: total,
        covered_changed_lines: covered,
        percent,
        files,
    }
}

fn format_line_ranges(lines: &[u32]) -> String {
    if lines.is_empty() {
        return String::new();
    }
    let mut parts = Vec::new();
    let mut start = lines[0];
    let mut end = lines[0];
    for &ln in &lines[1..] {
        if ln == end + 1 {
            end = ln;
        } else {
            if start == end {
                parts.push(start.to_string());
            } else {
                parts.push(format!("{start}-{end}"));
            }
            start = ln;
            end = ln;
        }
    }
    if start == end {
        parts.push(start.to_string());
    } else {
        parts.push(format!("{start}-{end}"));
    }
    parts.join(",")
}

pub fn format_diff_cov_term(summary: &DiffCoverageSummary) -> String {
    let mut out = String::new();
    if summary.total_changed_lines == 0 {
        let _ = writeln!(
            out,
            "Diff coverage (vs {}): 100.0% (0/0 executable changed lines)",
            summary.base_label
        );
        return out;
    }
    let _ = writeln!(
        out,
        "Diff coverage (vs {}): {:.1}% ({}/{} executable changed lines)",
        summary.base_label,
        summary.percent,
        summary.covered_changed_lines,
        summary.total_changed_lines
    );
    for f in &summary.files {
        if f.missing_lines.is_empty() {
            let _ = writeln!(
                out,
                "  {} {:.1}% ({}/{})",
                f.rel_path,
                f.percent,
                f.covered_lines.len(),
                f.changed_executable_lines.len()
            );
        } else {
            let _ = writeln!(
                out,
                "  {} {:.1}% ({}/{}) missing: {}",
                f.rel_path,
                f.percent,
                f.covered_lines.len(),
                f.changed_executable_lines.len(),
                format_line_ranges(&f.missing_lines)
            );
        }
    }
    out
}

pub fn attach_llm_fields(
    summary_obj: &mut Value,
    diff_cov: &DiffCoverageSummary,
    fail_under_failed: bool,
) {
    let pct = (diff_cov.percent * 100.0).round() / 100.0;
    summary_obj["diff_cov_pct"] = json!(pct);
    summary_obj["diff_cov_lines"] =
        json!([diff_cov.covered_changed_lines, diff_cov.total_changed_lines]);
    let mut missing = BTreeMap::new();
    for f in &diff_cov.files {
        if !f.missing_lines.is_empty() {
            missing.insert(f.rel_path.clone(), f.missing_lines.clone());
        }
    }
    if !missing.is_empty() {
        let mut obj = Map::new();
        for (k, v) in missing {
            obj.insert(k, json!(v));
        }
        summary_obj["diff_cov_missing"] = Value::Object(obj);
    }
    if fail_under_failed {
        summary_obj["diff_cov_fail_under_failed"] = json!(true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coverage::FileCoverage;

    #[test]
    fn parses_unified_diff_hunks_and_skips_deletions_and_non_python() {
        let diff = "\
diff --git a/src/pkg/app.py b/src/pkg/app.py
--- a/src/pkg/app.py
+++ b/src/pkg/app.py
@@ -1,0 +2,3 @@
+x = 1
+y = 2
+z = 3
@@ -10,2 +13,0 @@
@@ -20 +22 @@
+return x
diff --git a/README.md b/README.md
--- a/README.md
+++ b/README.md
@@ -1 +1 @@
+hello
diff --git a/src/pkg/old.py b/src/pkg/old.py
--- a/src/pkg/old.py
+++ /dev/null
@@ -1,3 +0,0 @@
";
        let parsed = parse_unified_diff_lines(diff);
        assert_eq!(parsed.len(), 1);
        let lines = &parsed["src/pkg/app.py"];
        let mut sorted: Vec<u32> = lines.iter().copied().collect();
        sorted.sort();
        assert_eq!(sorted, vec![2, 3, 4, 22]);
    }

    #[test]
    fn intersects_changed_lines_with_executable_statements_only() {
        let cov = CoverageSummary {
            total_statements: 4,
            covered_statements: 2,
            total_excluded: 0,
            percent: 50.0,
            files: vec![FileCoverage {
                rel_path: "src/app.py".to_string(),
                executable_lines: vec![1, 3, 4, 8],
                hit_lines: vec![1, 3],
                missing_lines: vec![4, 8],
                excluded_lines: vec![],
                percent: 50.0,
            }],
        };
        let mut changed = FxHashMap::default();
        // Line 2 is a comment/blank line (not in executable_lines) so it must be ignored.
        changed.insert(
            "src/app.py".to_string(),
            ChangedLines::Lines([2u32, 3, 4].into_iter().collect()),
        );
        let dc = build_diff_coverage_summary(&cov, "HEAD", &changed);
        assert_eq!(dc.total_changed_lines, 2);
        assert_eq!(dc.covered_changed_lines, 1);
        assert!((dc.percent - 50.0).abs() < 1e-9);
        assert_eq!(dc.files[0].missing_lines, vec![4]);
        let term = format_diff_cov_term(&dc);
        assert!(term.contains("Diff coverage (vs HEAD): 50.0% (1/2 executable changed lines)"));
        assert!(term.contains("missing: 4"));

        let mut llm = json!({"t": "summary"});
        attach_llm_fields(&mut llm, &dc, true);
        assert_eq!(llm["diff_cov_pct"], json!(50.0));
        assert_eq!(llm["diff_cov_lines"], json!([1, 2]));
        assert_eq!(llm["diff_cov_missing"]["src/app.py"], json!([4]));
        assert_eq!(llm["diff_cov_fail_under_failed"], json!(true));
    }

    #[test]
    fn zero_changed_executable_lines_reports_100_percent() {
        let cov = CoverageSummary {
            total_statements: 0,
            covered_statements: 0,
            total_excluded: 0,
            percent: 100.0,
            files: Vec::new(),
        };
        let dc = build_diff_coverage_summary(&cov, "HEAD", &FxHashMap::default());
        assert_eq!(dc.percent, 100.0);
        assert_eq!(dc.total_changed_lines, 0);
    }

    #[test]
    fn collects_changed_lines_relative_to_subdirectory_root() {
        let dir = std::env::temp_dir().join(format!("ryjin_diff_cov_sub_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sub = dir.join("packages/alpha");
        std::fs::create_dir_all(sub.join("pkg")).unwrap();
        std::fs::create_dir_all(dir.join("other")).unwrap();
        std::fs::write(sub.join("pkg/mod.py"), "x = 1\n").unwrap();
        std::fs::write(dir.join("other/skip.py"), "y = 1\n").unwrap();

        let git = |args: &[&str]| {
            let st = Command::new("git")
                .args(args)
                .current_dir(&dir)
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?} failed");
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "Test"]);
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "init"]);

        std::fs::write(sub.join("pkg/mod.py"), "x = 1\nz = 2\n").unwrap();
        std::fs::write(sub.join("pkg/new.py"), "a = 1\n").unwrap();
        std::fs::write(dir.join("other/skip.py"), "y = 2\n").unwrap();

        let (_label, changed) = collect_changed_lines(&sub, None).unwrap();
        assert!(matches!(
            changed.get("pkg/mod.py"),
            Some(ChangedLines::Lines(s)) if s.contains(&2)
        ));
        assert!(matches!(changed.get("pkg/new.py"), Some(ChangedLines::All)));
        assert!(!changed.contains_key("other/skip.py"));
        assert!(!changed.contains_key("packages/alpha/pkg/mod.py"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unquotes_git_paths_handles_unborn_staged_files_and_errors_outside_git() {
        let quoted_diff = "+++ \"b/caf\\303\\251.py\"\n@@ -0,0 +1,2 @@\n+a = 1\n+b = 2\n";
        let parsed = parse_unified_diff_lines(quoted_diff);
        assert!(
            parsed.contains_key("café.py"),
            "got keys: {:?}",
            parsed.keys()
        );

        let non_git =
            std::env::temp_dir().join(format!("ryjin_diff_nongit_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&non_git);
        std::fs::create_dir_all(&non_git).unwrap();
        assert!(collect_changed_lines(&non_git, None).is_err());
        let _ = std::fs::remove_dir_all(&non_git);

        let unborn = std::env::temp_dir().join(format!("ryjin_diff_unborn_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&unborn);
        std::fs::create_dir_all(&unborn).unwrap();
        let st = Command::new("git")
            .args(["init", "-q"])
            .current_dir(&unborn)
            .status()
            .unwrap();
        assert!(st.success());
        std::fs::write(unborn.join("staged.py"), "x = 1\n").unwrap();
        let st2 = Command::new("git")
            .args(["add", "staged.py"])
            .current_dir(&unborn)
            .status()
            .unwrap();
        assert!(st2.success());
        let (_lbl, changed) = collect_changed_lines(&unborn, None).unwrap();
        assert!(matches!(
            changed.get("staged.py"),
            Some(ChangedLines::Lines(s)) if s.contains(&1)
        ));
        let _ = std::fs::remove_dir_all(&unborn);
    }

    #[test]
    fn forces_standard_prefixes_despite_user_git_diff_config() {
        let dir = std::env::temp_dir().join(format!("ryjin_diff_prefix_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/calc.py"), "x = 1\n").unwrap();
        let git = |args: &[&str]| {
            let st = Command::new("git")
                .args(args)
                .current_dir(&dir)
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?} failed");
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "Test"]);
        git(&["config", "diff.mnemonicPrefix", "true"]);
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "init"]);
        std::fs::write(dir.join("src/calc.py"), "x = 1\ny = 2\n").unwrap();
        let (_lbl, changed_mn) = collect_changed_lines(&dir, None).unwrap();
        assert!(matches!(
            changed_mn.get("src/calc.py"),
            Some(ChangedLines::Lines(s)) if s.contains(&2)
        ));
        git(&["config", "diff.mnemonicPrefix", "false"]);
        git(&["config", "diff.noprefix", "true"]);
        git(&["config", "diff.srcPrefix", "old/"]);
        git(&["config", "diff.dstPrefix", "new/"]);
        let (_lbl2, changed_np) = collect_changed_lines(&dir, None).unwrap();
        assert!(matches!(
            changed_np.get("src/calc.py"),
            Some(ChangedLines::Lines(s)) if s.contains(&2)
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
