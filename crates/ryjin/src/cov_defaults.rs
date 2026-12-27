//! Native `covdefaults` plugin support: default omits (`subtract_omit`), platform/implementation
//! pragmas, Python version pragmas (`>=3.X cover` and `no cover (<3.X)`), and partial branch rules.

use crate::cov_config::ResolvedCovConfig;
use rustc_hash::{FxHashMap, FxHashSet};
use std::path::Path;
use std::sync::{Mutex, OnceLock};

pub const COVDEFAULTS_DEFAULT_OMIT: &[&str] = &[
    "*/__main__.py",
    "*/*_pb2.py",
    "*/*_pb2_grpc.py",
    "*/setup.py",
];

fn parse_major_minor(raw: &str) -> Option<(u32, u32)> {
    let mut parts = raw.trim().split('.');
    let maj = parts.next()?.parse::<u32>().ok()?;
    let min = parts.next()?.parse::<u32>().ok()?;
    Some((maj, min))
}

/// Detect the target Python `(major, minor)` version from adjacent `pyvenv.cfg` or a cached probe.
pub fn detect_python_minor_version(root: &Path, python: Option<&Path>) -> Option<(u32, u32)> {
    let py = crate::daemon::resolve_python(root, python);
    if let Some(venv_dir) = py.parent().and_then(Path::parent) {
        let cfg_path = venv_dir.join("pyvenv.cfg");
        if let Ok(txt) = std::fs::read_to_string(&cfg_path) {
            for key in ["version_info", "version"] {
                for line in txt.lines() {
                    if let Some((k, v)) = line.split_once('=')
                        && k.trim() == key
                        && let Some(ver) = parse_major_minor(v)
                    {
                        return Some(ver);
                    }
                }
            }
        }
    }
    type PyVersionCache = Mutex<FxHashMap<String, Option<(u32, u32)>>>;
    static CACHE: OnceLock<PyVersionCache> = OnceLock::new();
    let key = py.to_string_lossy().into_owned();
    if let Some(cached) = CACHE
        .get_or_init(|| Mutex::new(FxHashMap::default()))
        .lock()
        .ok()
        .and_then(|m| m.get(&key).copied())
    {
        return cached;
    }
    let mut cmd = std::process::Command::new(&py);
    crate::daemon::configure_python_child_env(&mut cmd, &py);
    let out = cmd
        .args([
            "-c",
            "import sys; print(f'{sys.version_info[0]}.{sys.version_info[1]}')",
        ])
        .stderr(std::process::Stdio::null())
        .output()
        .ok();
    let ver = out
        .filter(|o| o.status.success())
        .and_then(|o| parse_major_minor(&String::from_utf8_lossy(&o.stdout)));
    if let Ok(mut m) = CACHE
        .get_or_init(|| Mutex::new(FxHashMap::default()))
        .lock()
    {
        m.insert(key, ver);
    }
    ver
}

fn int_gt_regex(n: u32) -> String {
    if n >= 99 {
        return r"[1-9]\d{2,}".to_string();
    }
    let tens = n / 10;
    let ones = n % 10;
    let mut alts = Vec::new();
    if ones < 9 {
        if tens == 0 {
            alts.push(format!("[{}-9]", ones + 1));
        } else {
            alts.push(format!("{tens}[{}-9]", ones + 1));
        }
    }
    if tens < 9 {
        alts.push(format!("[{}-9][0-9]", tens + 1));
    }
    alts.push(r"[1-9][0-9]{2,}".to_string());
    alts.join("|")
}

fn int_lt_regex(n: u32) -> Option<String> {
    if n == 0 {
        return None;
    }
    if n <= 10 {
        return Some(format!("[0-{}]", n - 1));
    }
    let m = (n - 1).min(99);
    let tens = m / 10;
    let ones = m % 10;
    let mut alts = vec!["[0-9]".to_string()];
    if tens > 1 {
        alts.push(format!("[1-{}][0-9]", tens - 1));
    }
    alts.push(format!("{tens}[0-{ones}]"));
    Some(alts.join("|"))
}

/// Build `covdefaults`-compatible exclusion regexes using NFA-safe patterns (no lookaheads).
pub fn covdefaults_exclude_patterns(py_ver: Option<(u32, u32)>) -> Vec<String> {
    let mut out = vec![
        // Match unconditional `pragma: no cover` without shadowing `pragma: no cover (<OP>3.X)`.
        r"(?i)pragma:\s*no\s*cover\b(?:\s*$|\s+[^(\s]|\s*[^(\s\w]|\s*\(\s*[^<>=!])".to_string(),
        r"raise AssertionError".to_string(),
        r"raise NotImplementedError".to_string(),
        r"return NotImplemented".to_string(),
        r"^\s*raise$".to_string(),
        r#"if __name__ == ['"]__main__['"]:"#.to_string(),
        r"^\s*\.\.\.\s*$".to_string(),
        r":\s*\.\.\.(?:\s*#.*)?$".to_string(),
        r"if (?:False|(?:typing\.|t\.)?TYPE_CHECKING):".to_string(),
        r#"->\s*['"]?NoReturn['"]?:"#.to_string(),
        r"^\s*assert_never\b".to_string(),
        r"#\s*pragma:\s*no\s+cpython(?:\s+cover)?\b".to_string(),
        r"#\s*pragma:\s*cpython\s+no\s+cover\b".to_string(),
        r"#\s*pragma:\s*pypy\s+cover\b".to_string(),
    ];

    let active_platforms: &[&str] = if cfg!(windows) {
        &["win32", "nt"]
    } else if cfg!(target_os = "macos") {
        &["darwin", "posix"]
    } else if cfg!(target_os = "linux") {
        &["linux", "posix"]
    } else if cfg!(unix) {
        &["posix"]
    } else {
        &[]
    };
    for plat in [
        "win32", "nt", "posix", "darwin", "linux", "cygwin", "freebsd", "msys",
    ] {
        if active_platforms.contains(&plat) {
            out.push(format!(r"#\s*pragma:\s*no\s+{plat}\s+cover\b"));
            out.push(format!(r"#\s*pragma:\s*{plat}\s+no\s+cover\b"));
        } else {
            out.push(format!(r"#\s*pragma:\s*{plat}\s+cover\b"));
        }
    }

    if let Some((maj, cur)) = py_ver {
        let gt = int_gt_regex(cur);
        let ge = if cur == 0 {
            r"\d+".to_string()
        } else {
            int_gt_regex(cur - 1)
        };
        let lt = int_lt_regex(cur);
        let le = int_lt_regex(cur + 1).unwrap_or_else(|| "0".to_string());

        // `pragma: <OP>3.X cover`: cover only when current version satisfies `<OP>3.X`.
        out.push(format!(
            r"#\s*pragma:\s*>={maj}\.(?:{gt})(?:\.\d+)*\s+cover\b"
        ));
        out.push(format!(
            r"#\s*pragma:\s*>{maj}\.(?:{ge})(?:\.\d+)*\s+cover\b"
        ));
        if let Some(ref lt_re) = lt {
            out.push(format!(
                r"#\s*pragma:\s*<={maj}\.(?:{lt_re})(?:\.\d+)*\s+cover\b"
            ));
        }
        out.push(format!(
            r"#\s*pragma:\s*<{maj}\.(?:{le})(?:\.\d+)*\s+cover\b"
        ));
        if let Some(ref lt_re) = lt {
            out.push(format!(
                r"#\s*pragma:\s*=={maj}\.(?:{lt_re}|{gt})(?:\.\d+)*\s+cover\b"
            ));
        } else {
            out.push(format!(
                r"#\s*pragma:\s*=={maj}\.(?:{gt})(?:\.\d+)*\s+cover\b"
            ));
        }
        out.push(format!(r"#\s*pragma:\s*!={maj}\.{cur}(?:\.\d+)*\s+cover\b"));

        // `pragma: no cover (<OP>3.X)`: exclude when current version satisfies `<OP>3.X`.
        out.push(format!(
            r"(?i)#\s*pragma:\s*no\s*cover\s*\(\s*<\s*{maj}\.(?:{gt})(?:\.\d+)*\s*\)"
        ));
        out.push(format!(
            r"(?i)#\s*pragma:\s*no\s*cover\s*\(\s*<=\s*{maj}\.(?:{ge})(?:\.\d+)*\s*\)"
        ));
        if let Some(ref lt_re) = lt {
            out.push(format!(
                r"(?i)#\s*pragma:\s*no\s*cover\s*\(\s*>\s*{maj}\.(?:{lt_re})(?:\.\d+)*\s*\)"
            ));
        }
        out.push(format!(
            r"(?i)#\s*pragma:\s*no\s*cover\s*\(\s*>=\s*{maj}\.(?:{le})(?:\.\d+)*\s*\)"
        ));
        out.push(format!(
            r"(?i)#\s*pragma:\s*no\s*cover\s*\(\s*==\s*{maj}\.{cur}(?:\.\d+)*\s*\)"
        ));
        if let Some(ref lt_re) = lt {
            out.push(format!(
                r"(?i)#\s*pragma:\s*no\s*cover\s*\(\s*!=\s*{maj}\.(?:{lt_re}|{gt})(?:\.\d+)*\s*\)"
            ));
        } else {
            out.push(format!(
                r"(?i)#\s*pragma:\s*no\s*cover\s*\(\s*!=\s*{maj}\.(?:{gt})(?:\.\d+)*\s*\)"
            ));
        }
    }

    out
}

/// Partial-branch patterns added when `covdefaults` is active so platform/version guards do not
/// trigger false partial-branch failures on a single platform or Python version.
pub fn covdefaults_partial_branch_patterns() -> Vec<String> {
    vec![
        r"(?i)pragma:\s*no\s*branch\b".to_string(),
        r"^\s*while (?:True|1|False|0)\s*:".to_string(),
        r"#\s*pragma:\s*(?:nt|posix|cygwin|darwin|linux|freebsd|msys|win32|cpython|pypy)\s+(?:no\s+)?cover\b".to_string(),
        r"#\s*pragma:\s*no\s+(?:nt|posix|cygwin|darwin|linux|freebsd|msys|win32|cpython|pypy)(?:\s+cover)?\b".to_string(),
        r"#\s*pragma:\s*(?:>=?|<=?|==|!=)\d+\.\d+(?:\.\d+)*\s+cover\b".to_string(),
        r"(?i)#\s*pragma:\s*no\s*cover\s*\(\s*(?:>=?|<=?|==|!=)\s*\d+\.\d+(?:\.\d+)*\s*\)".to_string(),
    ]
}

pub struct CovdefaultsApplyArgs<'a> {
    pub plugins: &'a [String],
    pub subtract_omit: &'a [String],
    pub explicit_branch: Option<bool>,
    pub has_explicit_exclude_lines: bool,
    pub exclude_also_extra: &'a [String],
    pub fill_fail_under: bool,
    pub has_explicit_fail_under: bool,
    pub root: &'a Path,
    pub python: Option<&'a Path>,
}

fn extend_unique(target: &mut Vec<String>, extras: impl IntoIterator<Item = String>) {
    let mut seen: FxHashSet<String> = target.iter().cloned().collect();
    for item in extras {
        if seen.insert(item.clone()) {
            target.push(item);
        }
    }
}

pub fn apply_covdefaults_plugins(
    resolved: &mut ResolvedCovConfig,
    args: &CovdefaultsApplyArgs<'_>,
) {
    for raw in args.plugins {
        let name = raw.trim();
        if name.is_empty() {
            continue;
        }
        if name == "covdefaults" {
            resolved.covdefaults_enabled = true;
        } else if name.eq_ignore_ascii_case("coverage_conditional_plugin") {
            // Handled natively in cov_conditional.
        } else if !resolved.unknown_plugins.iter().any(|p| p == name) {
            resolved.unknown_plugins.push(name.to_string());
        }
    }
    if resolved.covdefaults_enabled {
        resolved.branch_enabled = args.explicit_branch.unwrap_or(true);
        resolved.explicit_branch_config = args.explicit_branch == Some(true);

        let sub_set: FxHashSet<&str> = args.subtract_omit.iter().map(|s| s.trim()).collect();
        extend_unique(
            &mut resolved.omit,
            COVDEFAULTS_DEFAULT_OMIT.iter().map(|s| (*s).to_string()),
        );
        if !sub_set.is_empty() {
            resolved.omit.retain(|p| !sub_set.contains(p.trim()));
        }

        if args.fill_fail_under && resolved.fail_under.is_none_or(|v| v == 0.0) {
            resolved.fail_under = Some(100.0);
        }

        let py_ver = detect_python_minor_version(args.root, args.python);
        let cov_pats = covdefaults_exclude_patterns(py_ver);
        if !args.has_explicit_exclude_lines {
            resolved.exclude_patterns = cov_pats;
            extend_unique(
                &mut resolved.exclude_patterns,
                args.exclude_also_extra.iter().cloned(),
            );
        } else {
            extend_unique(&mut resolved.exclude_patterns, cov_pats);
        }
        extend_unique(
            &mut resolved.partial_branch_patterns,
            covdefaults_partial_branch_patterns(),
        );
    } else if let Some(b) = args.explicit_branch {
        resolved.branch_enabled = b;
        resolved.explicit_branch_config = b;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cov_exclude::ExcludeMatcher;

    #[test]
    fn version_pragmas_support_both_cover_and_no_cover_forms() {
        let m = ExcludeMatcher::new(&covdefaults_exclude_patterns(Some((3, 14))));

        // Unconditional `pragma: no cover` still excludes.
        assert!(m.is_excluded("x = 1  # pragma: no cover"));
        assert!(m.is_excluded("x = 1  # pragma: no cover: defensive"));
        assert!(m.is_excluded("x = 1  # pragma: no cover (defensive)"));

        // Form A: `pragma: <OP>3.X cover` (exclude when condition is FALSE for 3.14).
        assert!(!m.is_excluded("x = 1  # pragma: >=3.14 cover"));
        assert!(!m.is_excluded("x = 1  # pragma: >=3.12 cover"));
        assert!(m.is_excluded("x = 1  # pragma: >=3.15 cover"));

        assert!(!m.is_excluded("x = 1  # pragma: >3.13 cover"));
        assert!(m.is_excluded("x = 1  # pragma: >3.14 cover"));
        assert!(m.is_excluded("x = 1  # pragma: >3.15 cover"));

        assert!(m.is_excluded("x = 1  # pragma: <=3.13 cover"));
        assert!(!m.is_excluded("x = 1  # pragma: <=3.14 cover"));
        assert!(!m.is_excluded("x = 1  # pragma: <=3.15 cover"));

        assert!(m.is_excluded("x = 1  # pragma: <3.14 cover"));
        assert!(m.is_excluded("x = 1  # pragma: <3.12 cover"));
        assert!(!m.is_excluded("x = 1  # pragma: <3.15 cover"));

        assert!(!m.is_excluded("x = 1  # pragma: ==3.14 cover"));
        assert!(m.is_excluded("x = 1  # pragma: ==3.13 cover"));
        assert!(m.is_excluded("x = 1  # pragma: ==3.15 cover"));

        assert!(m.is_excluded("x = 1  # pragma: !=3.14 cover"));
        assert!(!m.is_excluded("x = 1  # pragma: !=3.13 cover"));

        // Form B: `pragma: no cover (<OP>3.X)` (exclude when condition is TRUE for 3.14).
        assert!(!m.is_excluded("x = 1  # pragma: no cover (<3.12)"));
        assert!(!m.is_excluded("x = 1  # pragma: no cover (<3.14)"));
        assert!(m.is_excluded("x = 1  # pragma: no cover (<3.15)"));

        assert!(!m.is_excluded("x = 1  # pragma: no cover (<=3.13)"));
        assert!(m.is_excluded("x = 1  # pragma: no cover (<=3.14)"));
        assert!(m.is_excluded("x = 1  # pragma: no cover (<=3.15)"));

        assert!(m.is_excluded("x = 1  # pragma: no cover (>3.13)"));
        assert!(!m.is_excluded("x = 1  # pragma: no cover (>3.14)"));
        assert!(!m.is_excluded("x = 1  # pragma: no cover (>3.15)"));

        assert!(m.is_excluded("x = 1  # pragma: no cover (>=3.12)"));
        assert!(m.is_excluded("x = 1  # pragma: no cover (>=3.14)"));
        assert!(!m.is_excluded("x = 1  # pragma: no cover (>=3.15)"));

        assert!(m.is_excluded("x = 1  # pragma: no cover (==3.14)"));
        assert!(!m.is_excluded("x = 1  # pragma: no cover (==3.13)"));

        assert!(!m.is_excluded("x = 1  # pragma: no cover (!=3.14)"));
        assert!(m.is_excluded("x = 1  # pragma: no cover (!=3.13)"));
        assert!(m.is_excluded("x = 1  # pragma: no cover (!=3.15)"));
    }
}
