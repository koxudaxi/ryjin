use super::*;

#[test]
fn format_line_ranges_collapses_contiguous_runs() {
    assert_eq!(format_line_ranges(&[]), "");
    assert_eq!(format_line_ranges(&[3]), "3");
    assert_eq!(format_line_ranges(&[1, 2, 3, 5, 7, 8]), "1-3, 5, 7-8");
}

#[test]
fn coverage_report_renderers_produce_valid_outputs() {
    let summary = CoverageSummary {
        total_statements: 4,
        covered_statements: 3,
        total_excluded: 0,
        percent: 75.0,
        files: vec![FileCoverage {
            rel_path: "pkg/mod.py".to_string(),
            executable_lines: vec![1, 2, 3, 4],
            hit_lines: vec![1, 2, 4],
            missing_lines: vec![3],
            excluded_lines: vec![],
            percent: 75.0,
        }],
    };
    assert!(render_term_report(&summary, true).contains("75.0%"));
    assert!(render_term_report(&summary, true).contains("3"));
    assert!(render_cobertura_xml(&summary).contains(r#"line number="3" hits="0""#));
    assert!(render_lcov(&summary).contains("DA:3,0"));
    assert!(render_json_report(&summary).unwrap().contains("75.0"));
}

#[test]
fn build_coverage_summary_scopes_to_cov_sources() {
    let dir = std::env::temp_dir().join(format!("ryjin_covsrc_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("pkg")).unwrap();
    std::fs::create_dir_all(dir.join("pkg").join("tests")).unwrap();
    std::fs::create_dir_all(dir.join("other")).unwrap();
    std::fs::write(dir.join("pkg").join("mod_a.py"), "x = 1\ny = 2\n").unwrap();
    std::fs::write(
        dir.join("pkg").join("tests").join("test_a.py"),
        "def test_ok():\n    assert True\n",
    )
    .unwrap();
    std::fs::write(dir.join("other").join("unrelated.py"), "z = 3\n").unwrap();

    let mut hits = FxHashMap::default();
    hits.insert("pkg/mod_a.py".to_string(), vec![1]);
    let summary = build_coverage_summary(&dir, &hits, &["pkg".to_string()]);
    assert_eq!(summary.files.len(), 1);
    assert_eq!(summary.files[0].rel_path, "pkg/mod_a.py");
    assert_eq!(summary.total_statements, 2);
    assert_eq!(summary.covered_statements, 1);
    assert!((summary.percent - 50.0).abs() < 1e-6);
    assert!(resolve_cov_source_paths(&dir, &[".".to_string()]).is_none());
    assert!(resolve_cov_source_paths(&dir, &["missing_pkg".to_string()]).is_none());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn explicit_test_cov_source_includes_tests_while_bare_excludes_them() {
    let mut collected = FxHashSet::default();
    collected.insert("tests/test_a.py".to_string());

    assert!(!is_source_file_in_scope("tests/test_a.py", &[], &collected));
    assert!(!is_source_file_in_scope(
        "tests/support.py",
        &[],
        &collected
    ));
    assert!(!is_source_file_in_scope(
        "tests/test_a.py",
        &[".".to_string()],
        &collected
    ));
    assert!(!is_source_file_in_scope(
        "pkg/tests/test_a.py",
        &["pkg".to_string()],
        &collected
    ));

    let both = vec!["pkg".to_string(), "tests".to_string()];
    assert!(is_source_file_in_scope("pkg/a.py", &both, &collected));
    assert!(is_source_file_in_scope(
        "tests/support.py",
        &both,
        &collected
    ));
    assert!(is_source_file_in_scope(
        "tests/test_a.py",
        &both,
        &collected
    ));
}

#[test]
fn multi_decorator_and_match_case_statement_counting_matches_coverage_py() {
    let dir = std::env::temp_dir().join(format!("ryjin_covstmt_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("pkg")).unwrap();
    std::fs::write(
        dir.join("pkg").join("mod.py"),
        "@dec1\n@dec2\ndef f():\n    return 1\n\ndef g(x):\n    match x:\n        case 1:\n            return 10\n        case (\n            2\n            | 3\n        ):\n            return 20\n        case _:\n            return 30\n",
    )
    .unwrap();

    let hits = FxHashMap::default();
    let summary = build_coverage_summary(&dir, &hits, &["pkg".to_string()]);
    assert_eq!(summary.files.len(), 1);
    assert_eq!(
        summary.files[0].executable_lines,
        vec![1, 2, 3, 4, 6, 7, 8, 9, 10, 14, 15, 16]
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn pep649_python314_skips_valueless_class_annotations_unless_future_enabled() {
    let dir = std::env::temp_dir().join(format!("ryjin_cov_pep649_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("pkg")).unwrap();
    std::fs::write(
        dir.join("pkg").join("deferred.py"),
        "class Model:\n    a: int\n    b: int = 1\n    if True:\n        c: str\n    probe().field: int\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("pkg").join("future_ann.py"),
        "from __future__ import annotations\nclass Model:\n    a: int\n    b: int = 1\n",
    )
    .unwrap();

    let hits = FxHashMap::default();
    let cfg314 = ResolvedCovConfig {
        sources: vec!["pkg".to_string()],
        python_version: Some((3, 14)),
        ..ResolvedCovConfig::default()
    };
    let rep314 = analyze_coverage_with_branches(
        &dir,
        &hits,
        &FxHashMap::default(),
        &cfg314,
        &FxHashSet::default(),
    );
    let deferred314 = rep314
        .summary
        .files
        .iter()
        .find(|f| f.rel_path == "pkg/deferred.py")
        .unwrap();
    assert_eq!(deferred314.executable_lines, vec![1, 3, 4, 5, 6]);
    let future314 = rep314
        .summary
        .files
        .iter()
        .find(|f| f.rel_path == "pkg/future_ann.py")
        .unwrap();
    assert_eq!(future314.executable_lines, vec![1, 2, 3, 4]);

    let cfg313 = ResolvedCovConfig {
        sources: vec!["pkg".to_string()],
        python_version: Some((3, 13)),
        ..ResolvedCovConfig::default()
    };
    let rep313 = analyze_coverage_with_branches(
        &dir,
        &hits,
        &FxHashMap::default(),
        &cfg313,
        &FxHashSet::default(),
    );
    let deferred313 = rep313
        .summary
        .files
        .iter()
        .find(|f| f.rel_path == "pkg/deferred.py")
        .unwrap();
    assert_eq!(deferred313.executable_lines, vec![1, 2, 3, 4, 5, 6]);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn default_exclude_patterns_do_not_exclude_not_implemented_error() {
    let dir = std::env::temp_dir().join(format!("ryjin_cov_nie_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("pkg")).unwrap();
    std::fs::write(
        dir.join("pkg").join("base.py"),
        "class Base:\n    def hook(self):\n        raise NotImplementedError('override')\n",
    )
    .unwrap();

    let mut hits = FxHashMap::default();
    hits.insert("pkg/base.py".to_string(), vec![1, 2]);
    let summary = build_coverage_summary(&dir, &hits, &["pkg".to_string()]);
    assert_eq!(summary.files.len(), 1);
    assert_eq!(summary.files[0].executable_lines, vec![1, 2, 3]);
    assert_eq!(summary.files[0].missing_lines, vec![3]);

    let _ = std::fs::remove_dir_all(&dir);
}
