use super::*;
use std::path::Path;

#[test]
fn normalize_argv_routes_omitted_run_and_preserves_subcommands() {
    let s = |v: &[&str]| v.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();
    assert_eq!(normalize_argv(s(&["ryjin"])), s(&["ryjin", "run"]));
    assert_eq!(
        normalize_argv(s(&["ryjin", "-k", "foo"])),
        s(&["ryjin", "run", "-k", "foo"])
    );
    assert_eq!(
        normalize_argv(s(&["ryjin", "--root", "/repo", "tests/"])),
        s(&["ryjin", "--root", "/repo", "run", "tests/"])
    );
    assert_eq!(
        normalize_argv(s(&["ryjin", "collect", "tests/"])),
        s(&["ryjin", "collect", "tests/"])
    );
    assert_eq!(
        normalize_argv(s(&["ryjin", "doctor", "--json"])),
        s(&["ryjin", "doctor", "--json"])
    );
    assert_eq!(
        normalize_argv(s(&["ryjin", "--version"])),
        s(&["ryjin", "--version"])
    );
}

#[test]
fn parse_run_args_detects_passthrough_flags_and_ide_runners() {
    let s = |v: &[&str]| v.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();
    for case in [
        vec!["--pdb", "tests/"],
        vec!["-s", "-k", "foo"],
        vec!["--capture=no"],
        vec!["-p", "vscode_pytest", "tests/"],
        vec!["/opt/pycharm/_jb_pytest_runner.py", "tests/test_a.py"],
        vec!["--unknown-plugin-flag", "tests/"],
    ] {
        let mode = parse_run_args(&s(&case)).unwrap();
        assert!(
            matches!(mode, RunMode::Passthrough { .. }),
            "expected passthrough for {case:?}"
        );
    }
}

#[test]
fn parse_run_args_handles_native_v010_flags() {
    let s = |v: &[&str]| v.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();
    let mode = parse_run_args(&s(&[
        "-n",
        "auto",
        "--cov",
        "--cov-report=term-missing",
        "--cov-report=xml:out.xml",
        "--cov-fail-under",
        "80",
        "--timeout",
        "2.5",
        "--splits",
        "4",
        "--group",
        "2",
        "--randomly-seed",
        "42",
        "--llm",
        "--locals",
        "--probe",
        "pkg.mod:fn",
        "--vars",
        "x,y",
        "--max-hits",
        "3",
        "tests/",
    ]))
    .unwrap();
    let RunMode::Native(cfg) = mode else {
        panic!("expected native mode");
    };
    assert!(cfg.workers >= 1);
    assert!(cfg.cov);
    assert_eq!(cfg.cov_reports, vec!["term-missing", "xml:out.xml"]);
    assert_eq!(cfg.cov_fail_under, Some(80.0));
    assert_eq!(cfg.timeout_sec, Some(2.5));
    assert_eq!(cfg.shard, Some((2, 4)));
    assert_eq!(cfg.randomly_seed, Some(RandomlySeed::Seed(42)));
    assert!(cfg.llm && cfg.locals);
    assert_eq!(cfg.probes, vec!["pkg.mod:fn"]);
    assert_eq!(cfg.probe_vars, vec!["x", "y"]);
    assert_eq!(cfg.max_hits, 3);
    assert_eq!(cfg.paths, vec!["tests/"]);
}

#[test]
fn parse_run_args_handles_report_rerun_and_snapshot_flags() {
    let s = |v: &[&str]| v.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();
    let mode = parse_run_args(&s(&[
        "--junitxml",
        "reports/junit.xml",
        "--ctrf=reports/ctrf.json",
        "--reruns",
        "2",
        "--reruns-delay=0.25",
        "--only-rerun",
        "TimeoutError",
        "--only-rerun=ConnectionReset",
        "--snapshot-warn-unused",
        "--snapshot-details",
        "tests/",
    ]))
    .unwrap();
    let RunMode::Native(cfg) = mode else {
        panic!("expected native mode");
    };
    assert_eq!(cfg.junitxml, Some(PathBuf::from("reports/junit.xml")));
    assert_eq!(cfg.ctrf, Some(PathBuf::from("reports/ctrf.json")));
    assert_eq!(cfg.reruns, 2);
    assert_eq!(cfg.reruns_delay, 0.25);
    assert_eq!(cfg.only_rerun, vec!["TimeoutError", "ConnectionReset"]);
    assert!(cfg.snapshot_warn_unused);
    assert!(cfg.snapshot_details);

    let eq_mode = parse_run_args(&s(&[
        "--junit-xml=alt.xml",
        "--ctrf",
        "alt.json",
        "--reruns=3",
        "--reruns-delay",
        "0",
    ]))
    .unwrap();
    let RunMode::Native(eq_cfg) = eq_mode else {
        panic!("expected native mode");
    };
    assert_eq!(eq_cfg.junitxml, Some(PathBuf::from("alt.xml")));
    assert_eq!(eq_cfg.ctrf, Some(PathBuf::from("alt.json")));
    assert_eq!(eq_cfg.reruns, 3);
    assert_eq!(eq_cfg.reruns_delay, 0.0);
}

#[test]
fn parse_run_args_strips_ctrf_and_keeps_junitxml_on_passthrough() {
    let s = |v: &[&str]| v.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();
    let mode = parse_run_args(&s(&[
        "--pdb",
        "--junitxml=out.xml",
        "--ctrf",
        "out.json",
        "--ctrf=other.json",
        "tests/",
    ]))
    .unwrap();
    let RunMode::Passthrough { pytest_args, .. } = mode else {
        panic!("expected passthrough mode");
    };
    assert!(pytest_args.contains(&"--junitxml=out.xml".to_string()));
    assert!(!pytest_args.iter().any(|a| a.starts_with("--ctrf")));
    assert!(!pytest_args.contains(&"out.json".to_string()));
}

#[test]
fn parse_run_args_rejects_invalid_rerun_flags() {
    let s = |v: &[&str]| v.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();
    for bad in [
        vec!["--reruns", "abc"],
        vec!["--reruns=-1"],
        vec!["--reruns-delay", "-0.5"],
        vec!["--reruns-delay=NaN"],
        vec!["--reruns-delay", "inf"],
    ] {
        assert!(
            parse_run_args(&s(&bad)).is_err(),
            "expected error for {bad:?}"
        );
    }
}

#[test]
fn parse_run_args_handles_progress_quiet_and_default_workers() {
    let s = |v: &[&str]| v.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();
    assert!(RunConfig::default().workers >= 1);

    let RunMode::Native(cfg) = parse_run_args(&s(&["-q", "--progress=always"])).unwrap() else {
        panic!("expected native mode");
    };
    assert!(cfg.quiet);
    assert_eq!(cfg.progress, crate::progress::ProgressMode::Always);

    let RunMode::Native(cfg_no) = parse_run_args(&s(&["--no-progress"])).unwrap() else {
        panic!("expected native mode");
    };
    assert_eq!(cfg_no.progress, crate::progress::ProgressMode::Never);

    let RunMode::Native(cfg_sep) = parse_run_args(&s(&["--progress", "never"])).unwrap() else {
        panic!("expected native mode");
    };
    assert_eq!(cfg_sep.progress, crate::progress::ProgressMode::Never);

    for zero_args in [
        vec!["-n", "0"],
        vec!["-n0"],
        vec!["--workers=0"],
        vec!["--numprocesses", "0"],
    ] {
        let RunMode::Native(zcfg) = parse_run_args(&s(&zero_args)).unwrap() else {
            panic!("expected native mode for {zero_args:?}");
        };
        assert_eq!(zcfg.workers, 1, "expected 1 worker for {zero_args:?}");
        assert!(
            !zcfg.workers_auto,
            "expected workers_auto=false for {zero_args:?}"
        );
    }

    assert!(parse_run_args(&s(&["--progress=bogus"])).is_err());

    let RunMode::Passthrough { pytest_args, .. } = parse_run_args(&s(&[
        "--pdb",
        "--progress",
        "always",
        "--progress=never",
        "--no-progress",
        "-q",
        "tests/",
    ]))
    .unwrap() else {
        panic!("expected passthrough mode");
    };
    assert!(pytest_args.contains(&"-q".to_string()));
    assert!(!pytest_args.iter().any(|a| a.starts_with("--progress")));
    assert!(!pytest_args.contains(&"--no-progress".to_string()));
    assert!(!pytest_args.contains(&"always".to_string()));
}

#[test]
fn parse_run_args_handles_maxfail_lastfailed_and_cache_clear() {
    let s = |v: &[&str]| v.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();
    let RunMode::Native(c1) = parse_run_args(&s(&[
        "-x",
        "--lf",
        "--ff",
        "--lfnf=none",
        "--cache-clear",
        "tests/",
    ]))
    .unwrap() else {
        panic!("expected native");
    };
    assert_eq!(c1.maxfail, Some(1));
    assert!(c1.last_failed && c1.failed_first && c1.cache_clear);
    assert_eq!(c1.last_failed_no_failures.as_deref(), Some("none"));

    let RunMode::Native(c2) = parse_run_args(&s(&[
        "--exitfirst",
        "--maxfail=0",
        "--last-failed",
        "--failed-first",
        "--lfnf",
        "all",
    ]))
    .unwrap() else {
        panic!("expected native");
    };
    assert_eq!(c2.maxfail, Some(0));
    assert!(c2.last_failed && c2.failed_first);
    assert_eq!(c2.last_failed_no_failures.as_deref(), Some("all"));

    let RunMode::Native(c3) =
        parse_run_args(&s(&["--maxfail", "2", "--last-failed-no-failures=none"])).unwrap()
    else {
        panic!("expected native");
    };
    assert_eq!(c3.maxfail, Some(2));
    assert_eq!(c3.last_failed_no_failures.as_deref(), Some("none"));

    for bad in [
        vec!["--maxfail", "-1"],
        vec!["--maxfail=abc"],
        vec!["--maxfail=1.5"],
        vec!["--maxfail"],
        vec!["--lfnf=maybe"],
        vec!["--last-failed-no-failures", "skip"],
        vec!["--lfnf"],
    ] {
        assert!(
            parse_run_args(&s(&bad)).is_err(),
            "expected error for {bad:?}"
        );
    }

    let RunMode::Passthrough { pytest_args, .. } = parse_run_args(&s(&[
        "--pdb",
        "-x",
        "--exitfirst",
        "--maxfail=3",
        "--lf",
        "--ff",
        "--lfnf=none",
        "--last-failed-no-failures",
        "all",
        "--cache-clear",
        "tests/",
    ]))
    .unwrap() else {
        panic!("expected passthrough");
    };
    for kept in [
        "-x",
        "--exitfirst",
        "--maxfail=3",
        "--lf",
        "--ff",
        "--lfnf=none",
        "--last-failed-no-failures",
        "all",
        "--cache-clear",
    ] {
        assert!(pytest_args.contains(&kept.to_string()), "missing {kept}");
    }
}

#[test]
fn parse_run_args_handles_diff_cov_and_durations() {
    let s = |v: &[&str]| v.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();

    let RunMode::Native(c1) = parse_run_args(&s(&[
        "--diff-cov",
        "--diff-cov-fail-under=85.5",
        "--durations",
        "5",
        "--durations-min=0.01",
    ]))
    .unwrap() else {
        panic!("expected native");
    };
    assert!(c1.cov);
    assert_eq!(c1.diff_cov, Some(None));
    assert_eq!(c1.diff_cov_fail_under, Some(85.5));
    assert_eq!(c1.durations, Some(5));
    assert!((c1.durations_min - 0.01).abs() < 1e-9);

    let RunMode::Native(c2) = parse_run_args(&s(&[
        "--diff-cov=origin/main",
        "--diff-cov-fail-under",
        "90",
        "--durations=0",
        "--durations-min",
        "0",
    ]))
    .unwrap() else {
        panic!("expected native");
    };
    assert!(c2.cov);
    assert_eq!(c2.diff_cov, Some(Some("origin/main".to_string())));
    assert_eq!(c2.diff_cov_fail_under, Some(90.0));
    assert_eq!(c2.durations, Some(0));
    assert_eq!(c2.durations_min, 0.0);

    let RunMode::Native(c3) = parse_run_args(&s(&["--diff-cov", "HEAD~1", "tests/"])).unwrap()
    else {
        panic!("expected native");
    };
    assert_eq!(c3.diff_cov, Some(None));
    assert_eq!(c3.diff_cov_positional_candidate.as_deref(), Some("HEAD~1"));
    assert_eq!(c3.paths, vec!["tests/"]);

    for bad in [
        vec!["--durations", "-1"],
        vec!["--durations=abc"],
        vec!["--durations-min", "-0.1"],
        vec!["--durations-min=NaN"],
        vec!["--diff-cov-fail-under", "105"],
        vec!["--diff-cov-fail-under=-1"],
    ] {
        assert!(
            parse_run_args(&s(&bad)).is_err(),
            "expected error for {bad:?}"
        );
    }

    let RunMode::Passthrough { pytest_args, .. } = parse_run_args(&s(&[
        "--pdb",
        "--diff-cov=origin/main",
        "--diff-cov-fail-under",
        "80",
        "--durations=3",
        "--durations-min=0",
    ]))
    .unwrap() else {
        panic!("expected passthrough");
    };
    assert!(pytest_args.contains(&"--durations=3".to_string()));
    assert!(pytest_args.contains(&"--durations-min=0".to_string()));
    assert!(!pytest_args.iter().any(|a| a.starts_with("--diff-cov")));

    let RunMode::Passthrough {
        pytest_args: ref_args,
        ..
    } = parse_run_args(&s(&["--pdb", "--diff-cov", "origin/main", "tests/"])).unwrap()
    else {
        panic!("expected passthrough");
    };
    assert_eq!(ref_args, s(&["--pdb", "tests/"]));

    let RunMode::Passthrough {
        pytest_args: file_args,
        ..
    } = parse_run_args(&s(&["--pdb", "--diff-cov", "tests/test_a.py"])).unwrap()
    else {
        panic!("expected passthrough");
    };
    assert_eq!(file_args, s(&["--pdb", "tests/test_a.py"]));

    for bad in [
        vec!["--pdb", "--expect-red", "tests/"],
        vec!["--inline-snapshot=review", "--expect-red", "tests/"],
    ] {
        assert!(
            parse_run_args(&s(&bad)).is_err(),
            "expected error rejecting --expect-red with passthrough: {bad:?}"
        );
    }

    let tmp_root = std::env::temp_dir().join(format!("ryjin_cli_root_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_root);
    std::fs::create_dir_all(tmp_root.join("tests")).unwrap();
    let root_str = tmp_root.to_string_lossy().into_owned();
    let (parsed_root, _, _, stripped) = strip_ryjin_flags_for_passthrough(&s(&[
        "--pdb",
        "--diff-cov",
        "tests",
        "--root",
        &root_str,
    ]));
    assert_eq!(parsed_root, Some(tmp_root.clone()));
    assert_eq!(stripped, s(&["--pdb", "tests"]));
    let _ = std::fs::remove_dir_all(&tmp_root);
}

#[test]
fn parse_run_args_handles_ecosystem_flags_natively_and_rejects_invalid_values() {
    let s = |v: &[&str]| v.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();
    let RunMode::Native(cfg) = parse_run_args(&s(&[
        "--cov",
        "--cov-config",
        "cov.ini",
        "--no-cov-on-fail",
        "--cov-append",
        "--disable-warnings",
        "--import-mode=importlib",
        "--ignore-glob",
        "*_slow.py",
        "--ignore-glob=tests/skip_*.py",
        "--deselect",
        "tests/test_a.py::test_skip",
        "--deselect=tests/test_b.py::test_p[1]",
        "--basetemp",
        "tmp_base",
        "-c",
        "custom.ini",
        "--dist=loadgroup",
        "-p",
        "my_plugin",
        "-p",
        "no:warnings",
        "tests/",
    ]))
    .unwrap() else {
        panic!("expected native mode");
    };
    assert!(cfg.cov && cfg.no_cov_on_fail && cfg.cov_append);
    assert_eq!(cfg.cov_config, Some(PathBuf::from("cov.ini")));
    assert!(cfg.disable_warnings);
    assert_eq!(cfg.import_mode.as_deref(), Some("importlib"));
    assert_eq!(cfg.ignore_globs, vec!["*_slow.py", "tests/skip_*.py"]);
    assert_eq!(
        cfg.deselect,
        vec!["tests/test_a.py::test_skip", "tests/test_b.py::test_p[1]"]
    );
    assert_eq!(cfg.basetemp, Some(PathBuf::from("tmp_base")));
    assert_eq!(cfg.config_file, Some(PathBuf::from("custom.ini")));
    assert_eq!(cfg.dist.as_deref(), Some("loadgroup"));
    assert_eq!(cfg.plugins, vec!["my_plugin", "no:warnings"]);

    let RunMode::Native(cfg2) = parse_run_args(&s(&[
        "--disable-pytest-warnings",
        "--config-file=alt.toml",
        "--dist",
        "no",
        "-pno:cacheprovider",
        "-ccustom2.ini",
        "--cov-config=other.ini",
    ]))
    .unwrap() else {
        panic!("expected native mode");
    };
    assert!(!cfg2.cov);
    assert!(cfg2.disable_warnings);
    assert_eq!(cfg2.config_file, Some(PathBuf::from("custom2.ini")));
    assert_eq!(cfg2.dist.as_deref(), Some("no"));
    assert_eq!(cfg2.plugins, vec!["no:cacheprovider"]);
    assert_eq!(cfg2.cov_config, Some(PathBuf::from("other.ini")));

    for bad in [vec!["--import-mode=bogus"], vec!["--dist=unknown"]] {
        assert!(
            parse_run_args(&s(&bad)).is_err(),
            "expected error for {bad:?}"
        );
    }

    for pt in [
        vec!["--dist=each", "tests/"],
        vec!["--dist", "each", "tests/"],
        vec!["-p", "pytest_cov", "--cov", "tests/"],
        vec!["-p", "xdist", "-n", "2", "tests/"],
        vec!["-p", "rerunfailures", "tests/"],
        vec!["-p", "vscode_pytest", "tests/"],
        vec!["-p", "sugar", "tests/"],
        vec!["-p=pytest-clarity", "tests/"],
        vec!["-pteamcity", "tests/"],
    ] {
        assert!(
            matches!(
                parse_run_args(&s(&pt)).unwrap(),
                RunMode::Passthrough { .. }
            ),
            "expected passthrough for {pt:?}"
        );
    }

    // `--cov-branch` and `--cov-context` stay native.
    let RunMode::Native(cb) = parse_run_args(&s(&[
        "--cov-branch",
        "--cov-context=test",
        "-l",
        "--log-cli-level=INFO",
        "--rootdir",
        "sub",
        "--reuse-db",
        "--ds=myproj.settings",
        "--no-fast-asgi",
        "--warm",
        "--daemon-ttl=120",
        "--require-tests",
        "tests/",
    ]))
    .unwrap() else {
        panic!("expected native mode for expanded v0.3.0 flags");
    };
    assert!(cb.cov && cb.cov_branch);
    assert_eq!(cb.cov_context.as_deref(), Some("test"));
    assert!(cb.locals);
    assert_eq!(cb.log_cli_level.as_deref(), Some("INFO"));
    assert_eq!(cb.rootdir, Some(PathBuf::from("sub")));
    assert!(cb.requires_process_isolation);
    assert!(cb.extra_cli_args.contains(&"--reuse-db".to_string()));
    assert!(
        cb.extra_cli_args
            .contains(&"--ds=myproj.settings".to_string())
    );
    assert!(cb.no_fast_asgi && cb.warm && !cb.cold && cb.require_tests);
    assert_eq!(cb.daemon_ttl_sec, Some(120.0));

    // `validate_and_prepare_basetemp` rejects root, ancestors, and symlinked root aliases.
    let tmp = std::env::temp_dir().join(format!("ryjin_bt_val_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    assert!(crate::cli_flags::validate_and_prepare_basetemp(&tmp, Path::new(".")).is_err());
    assert!(crate::cli_flags::validate_and_prepare_basetemp(&tmp, Path::new("..")).is_err());
    assert!(crate::cli_flags::validate_and_prepare_basetemp(&tmp, Path::new("")).is_err());
    #[cfg(unix)]
    {
        let link = tmp
            .parent()
            .unwrap()
            .join(format!("ryjin_bt_link_{}", std::process::id()));
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&tmp, &link).unwrap();
        assert!(crate::cli_flags::validate_and_prepare_basetemp(&tmp, &link).is_err());
        let _ = std::fs::remove_file(&link);
    }
    let valid_bt = crate::cli_flags::validate_and_prepare_basetemp(&tmp, Path::new("nested/bt"))
        .expect("nested basetemp should be created");
    assert!(valid_bt.is_dir());
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn addopts_shlex_merging_override_and_passthrough_conflicts() {
    use crate::cli::cli_addopts::{
        CliUsageError, extract_config_file_from_str, parse_run_args_with_addopts_and_env,
        shlex_split,
    };

    assert_eq!(
        normalize_argv(vec!["ryjin".into(), "init".into(), "--agents".into(),]),
        vec!["ryjin", "init", "--agents"]
    );

    assert_eq!(
        shlex_split(r#"-k "foo bar" --ignore='a b/c.py' --cov=my\ pkg"#),
        vec!["-k", "foo bar", "--ignore=a b/c.py", "--cov=my pkg"]
    );
    assert_eq!(shlex_split(r#"-o addopts="""#), vec!["-o", "addopts="]);

    // `-c` detection ignores substrings inside other flags.
    assert_eq!(extract_config_file_from_str("--cov-config=cov.ini"), None);
    assert_eq!(
        extract_config_file_from_str("--cache-clear -k foo-cat"),
        None
    );
    assert_eq!(
        extract_config_file_from_str("-q -c custom.ini -k x"),
        Some(PathBuf::from("custom.ini"))
    );
    assert_eq!(
        extract_config_file_from_str("--config-file=alt.toml"),
        Some(PathBuf::from("alt.toml"))
    );

    // Pre-merge `[config_addopts..., PYTEST_ADDOPTS..., cli_args...]` and `-o addopts=` override.
    let tmp = std::env::temp_dir().join(format!("ryjin_addopts_unit_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    std::fs::write(
        tmp.join("pyproject.toml"),
        "[tool.pytest.ini_options]\naddopts = \"--cov=pkg --cov-fail-under=100 -m 'not slow'\"\n",
    )
    .unwrap();

    let s = |v: &[&str]| v.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();
    let RunMode::Native(cfg) =
        parse_run_args_with_addopts_and_env(&tmp, &s(&["tests/"]), Some("--maxfail=2 -W error"))
            .unwrap()
    else {
        panic!("expected native mode");
    };
    assert!(cfg.cov);
    assert_eq!(cfg.cov_sources, vec!["pkg"]);
    assert_eq!(cfg.cov_fail_under, Some(100.0));
    assert_eq!(cfg.markexpr.as_deref(), Some("not slow"));
    assert_eq!(cfg.maxfail, Some(2));
    assert_eq!(cfg.warnings, vec!["error"]);
    assert_eq!(cfg.paths, vec!["tests/"]);

    // `-o addopts=` clears configured `addopts` while preserving `PYTEST_ADDOPTS` and CLI args.
    let RunMode::Native(cleared) =
        parse_run_args_with_addopts_and_env(&tmp, &s(&["-o", "addopts=", "tests/"]), Some("-x"))
            .unwrap()
    else {
        panic!("expected native mode");
    };
    assert!(!cleared.cov);
    assert_eq!(cleared.cov_fail_under, None);
    assert_eq!(cleared.maxfail, Some(1));

    // Passthrough preserves only original CLI args (no double-merging of addopts/PYTEST_ADDOPTS).
    let RunMode::Passthrough {
        pytest_args,
        reason,
        llm,
        timeout_sec,
        ..
    } = parse_run_args_with_addopts_and_env(
        &tmp,
        &s(&["--pdb", "--llm", "--timeout", "5", "tests/"]),
        Some("-x"),
    )
    .unwrap()
    else {
        panic!("expected passthrough mode");
    };
    assert_eq!(pytest_args, s(&["--pdb", "tests/"]));
    assert!(reason.contains("--pdb"));
    assert!(llm);
    assert_eq!(timeout_sec, Some(5.0));

    // Semantic-altering flags fail with CliUsageError (exit code 4) on passthrough.
    for conflict in [
        vec!["--shard", "1/2", "--unknown-flag"],
        vec!["--splits=2", "--group=1", "--pdb"],
        vec!["--expect-red", "-s"],
    ] {
        let err = parse_run_args(&s(&conflict)).unwrap_err();
        assert!(
            err.downcast_ref::<CliUsageError>().is_some(),
            "expected CliUsageError for {conflict:?}, got {err:?}"
        );
    }

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn parse_run_args_handles_pyargs_natively_and_formats_usage_errors() {
    use crate::cli::cli_addopts::{CliUsageError, format_usage_error, pytest_usage_err};

    let s = |v: &[&str]| v.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();
    let RunMode::Native(cfg) =
        parse_run_args(&s(&["-n", "4", "--pyargs", "aiosqlite.tests.smoke"])).unwrap()
    else {
        panic!("expected native mode for --pyargs");
    };
    assert!(cfg.pyargs);
    assert_eq!(cfg.workers, 4);
    assert_eq!(cfg.paths, vec!["aiosqlite.tests.smoke"]);
    assert_eq!(
        cfg.extra_cli_args
            .iter()
            .filter(|a| a.as_str() == "--pyargs")
            .count(),
        1
    );

    // Duplicate `--pyargs` (e.g. from addopts + CLI) is deduplicated in `extra_cli_args`.
    let RunMode::Native(dup) = parse_run_args(&s(&["--pyargs", "--pyargs", "pkg.mod"])).unwrap()
    else {
        panic!("expected native mode");
    };
    assert!(dup.pyargs);
    assert_eq!(
        dup.extra_cli_args
            .iter()
            .filter(|a| a.as_str() == "--pyargs")
            .count(),
        1
    );

    // `--pyargs` is preserved during pytest passthrough (e.g. with `--pdb`).
    let RunMode::Passthrough { pytest_args, .. } =
        parse_run_args(&s(&["--pdb", "--pyargs", "pkg.mod"])).unwrap()
    else {
        panic!("expected passthrough mode");
    };
    assert_eq!(pytest_args, s(&["--pdb", "--pyargs", "pkg.mod"]));

    // Usage error formatting adds `ERROR:` once and never doubles it.
    assert_eq!(
        format_usage_error("file or directory not found: tests"),
        "ERROR: file or directory not found: tests"
    );
    assert_eq!(
        format_usage_error("ERROR: file or directory not found: tests\n"),
        "ERROR: file or directory not found: tests"
    );
    let err = pytest_usage_err("file or directory not found: tests");
    let usage = err
        .downcast_ref::<CliUsageError>()
        .expect("expected CliUsageError");
    assert_eq!(usage.0, "ERROR: file or directory not found: tests");
}

#[test]
fn parse_run_args_accepts_space_separated_tb_reportchars_and_no_migrations() {
    let s = |v: &[&str]| v.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();
    let RunMode::Native(cfg) = parse_run_args(&s(&[
        "--tb",
        "native",
        "-v",
        "-r",
        "sfxX",
        "--color",
        "auto",
        "--show-capture",
        "no",
        "tests/",
    ]))
    .unwrap() else {
        panic!("expected native mode for space-separated --tb/-r/--color/--show-capture");
    };
    assert_eq!(cfg.paths, vec!["tests/"]);

    let RunMode::Native(drf) = parse_run_args(&s(&["--no-migrations", "tests/"])).unwrap() else {
        panic!("expected native mode for --no-migrations");
    };
    assert!(drf.requires_process_isolation);
    assert!(drf.extra_cli_args.iter().any(|a| a == "--no-migrations"));
    assert_eq!(drf.paths, vec!["tests/"]);
}

#[test]
fn parse_run_args_space_separated_cov_is_ambiguity_safe() {
    use crate::cli_flags::cov_next_token_is_source;
    let s = |v: &[&str]| v.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();

    // Bare `--cov tests/` leaves `tests/` as a positional test target.
    let RunMode::Native(bare) = parse_run_args(&s(&["--cov", "tests/"])).unwrap() else {
        panic!("expected native mode");
    };
    assert!(bare.cov);
    assert!(bare.cov_sources.is_empty());
    assert_eq!(bare.paths, vec!["tests/"]);

    // Trailing value-taking flags do not trick lookahead into treating `tests` as a source.
    let RunMode::Native(with_flags) = parse_run_args(&s(&[
        "--cov",
        "./tests/",
        "-n",
        "2",
        "-k",
        "smoke",
        "--cov-report",
        "term",
    ]))
    .unwrap() else {
        panic!("expected native mode");
    };
    assert!(with_flags.cov);
    assert!(with_flags.cov_sources.is_empty());
    assert_eq!(with_flags.paths, vec!["./tests/"]);

    // Multi-source space-separated `--cov` including `tests` consumes all 4 sources.
    let RunMode::Native(dcg) = parse_run_args(&s(&[
        "--cov",
        "datamodel_code_generator",
        "--cov",
        "tests",
        "--cov",
        "scripts.ci_coverage",
        "--cov",
        "scripts.select_ci_test_shard",
        "--cov-report=",
    ]))
    .unwrap() else {
        panic!("expected native mode");
    };
    assert!(dcg.cov);
    assert_eq!(
        dcg.cov_sources,
        vec![
            "datamodel_code_generator",
            "tests",
            "scripts.ci_coverage",
            "scripts.select_ci_test_shard",
        ]
    );
    assert_eq!(dcg.cov_reports, vec![""]);
    assert!(dcg.paths.is_empty());

    // `--cov tests tests/a.py` consumes `tests` as source because a later positional target exists.
    let RunMode::Native(explicit_target) =
        parse_run_args(&s(&["--cov", "tests", "tests/a.py"])).unwrap()
    else {
        panic!("expected native mode");
    };
    assert_eq!(explicit_target.cov_sources, vec!["tests"]);
    assert_eq!(explicit_target.paths, vec!["tests/a.py"]);

    // Test files, `tests/...` subpaths, node ids, and flags are never consumed as `--cov` sources.
    for case in [
        vec!["--cov", "tests/test_a.py"],
        vec!["--cov", "unit_test.py"],
        vec!["--cov", "tests/sub/mod.py"],
        vec!["--cov", "tests/a.py::test_one"],
    ] {
        let RunMode::Native(c) = parse_run_args(&s(&case)).unwrap() else {
            panic!("expected native mode for {case:?}");
        };
        assert!(c.cov);
        assert!(
            c.cov_sources.is_empty(),
            "unexpected cov_sources for {case:?}"
        );
        assert_eq!(c.paths, vec![case[1]]);
    }

    // Lookahead recognizes `--test-part=` and stops at `--`.
    let with_part = s(&["--cov", "tests", "--test-part=tests/a.py@1/2"]);
    assert!(cov_next_token_is_source(&with_part, 0, false));
    let with_dd = s(&["--cov", "tests", "--", "tests/a.py"]);
    assert!(!cov_next_token_is_source(&with_dd, 0, false));
    let with_prior = s(&["--cov", "tests"]);
    assert!(cov_next_token_is_source(&with_prior, 0, true));
}
