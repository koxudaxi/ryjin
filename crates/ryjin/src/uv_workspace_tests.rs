use super::*;
use crate::uv_workspace_rebase::extract_dep_name;

#[test]
fn normalizes_names_and_routes_member_paths() {
    assert_eq!(normalize_pkg_name("My_Pkg.Core"), "my-pkg-core");
    assert_eq!(
        extract_dep_name("alpha_lib>=1.0; python_version>='3.11'"),
        Some("alpha-lib".to_string())
    );

    let ws_root_buf = std::env::temp_dir().join("ryjin_ws_unit_root");
    let ws_root = ws_root_buf.as_path();
    let mk = |name: &str, rel: &str, root: PathBuf, deps: &[&str], ign: &[&str]| WorkspaceMember {
        name: Some(name.into()),
        rel_path: rel.into(),
        root,
        deps: deps.iter().map(|s| (*s).into()).collect(),
        extra_ignores: ign.iter().map(|s| (*s).into()).collect(),
    };
    let members = vec![
        mk(
            "root",
            ".",
            ws_root.to_path_buf(),
            &[],
            &["packages/alpha", "packages/beta"],
        ),
        mk(
            "alpha",
            "packages/alpha",
            ws_root.join("packages/alpha"),
            &[],
            &[],
        ),
        mk(
            "beta",
            "packages/beta",
            ws_root.join("packages/beta"),
            &["alpha"],
            &[],
        ),
    ];
    let routed = route_paths_to_members(
        ws_root,
        &members,
        &["packages/alpha/tests/test_a.py::test_one".to_string()],
    );
    assert_eq!(
        routed,
        vec![(1, vec!["tests/test_a.py::test_one".to_string()])]
    );
    let abs_alpha = ws_root
        .join("packages/alpha/tests/test_a.py")
        .to_string_lossy()
        .into_owned();
    let abs_root = format!(
        "{}::test_r",
        ws_root.join("tests/test_root.py").to_string_lossy()
    );
    let abs_routed = route_paths_to_members(ws_root, &members, &[abs_alpha, abs_root]);
    assert_eq!(
        abs_routed,
        vec![
            (0, vec!["tests/test_root.py::test_r".to_string()]),
            (1, vec!["tests/test_a.py".to_string()]),
        ]
    );
    for mixed in [
        vec![
            "packages/alpha".to_string(),
            "packages/alpha/tests/test_a.py".to_string(),
        ],
        vec![
            "packages/alpha/tests/test_a.py".to_string(),
            "packages/alpha".to_string(),
        ],
    ] {
        assert_eq!(
            route_paths_to_members(ws_root, &members, &mixed),
            vec![(1, Vec::new())],
            "full-member selection must override narrower target: {mixed:?}"
        );
    }
    let seeds: BTreeSet<usize> = [1].into_iter().collect();
    let all = expand_reverse_dependents(&members, &seeds);
    assert_eq!(all, [1, 2].into_iter().collect());
}

#[test]
fn discovers_members_honoring_excludes() {
    let dir = std::env::temp_dir().join(format!("ryjin_ws_unit_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("packages/alpha")).unwrap();
    std::fs::create_dir_all(dir.join("packages/skipme")).unwrap();
    std::fs::write(
        dir.join("pyproject.toml"),
        "[tool.uv.workspace]\nmembers = [\"packages/*\"]\nexclude = [\"packages/skipme\"]\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("packages/alpha/pyproject.toml"),
        "[project]\nname = \"alpha\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("packages/skipme/pyproject.toml"),
        "[project]\nname = \"skipme\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let ws = discover_uv_workspace(&dir).unwrap().unwrap();
    assert_eq!(ws.len(), 1);
    assert_eq!(ws[0].rel_path, "packages/alpha");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn discovers_custom_python_files_routes_ancestor_root_tests_and_rebases_args() {
    let dir = std::env::temp_dir().join(format!("ryjin_ws_coords_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("packages/alpha/tests")).unwrap();
    std::fs::create_dir_all(dir.join("checks")).unwrap();
    std::fs::write(
        dir.join("pyproject.toml"),
        "[tool.uv.workspace]\nmembers = [\"packages/*\"]\n\n[tool.pytest.ini_options]\npython_files = [\"check_*.py\"]\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("checks/check_health.py"),
        "def test_ok():\n    assert True\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("packages/check_shared.py"),
        "def test_ok():\n    assert True\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("packages/alpha/pyproject.toml"),
        "[project]\nname = \"alpha\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();

    let ws = discover_uv_workspace(&dir).unwrap().unwrap();
    assert_eq!(ws.len(), 2);
    assert_eq!(ws[0].rel_path, ".");
    assert_eq!(ws[1].rel_path, "packages/alpha");

    // Ancestor directory containing a root-owned test routes to both root and descendant.
    let routed = route_paths_to_members(&dir, &ws, &["packages".into()]);
    assert_eq!(routed, vec![(0, vec!["packages".into()]), (1, Vec::new())]);

    // File-line probes become absolute workspace paths; module-qualified probes stay unchanged.
    let probes = rebase_probes_for_member(
        &dir,
        &[
            "packages/alpha/app/service.py:2".into(),
            "alpha.service:run".into(),
        ],
    );
    assert_eq!(
        probes[0],
        format!(
            "{}:2",
            std::path::absolute(dir.join("packages/alpha/app/service.py"))
                .unwrap()
                .display()
        )
    );
    assert_eq!(probes[1], "alpha.service:run");

    // Ignores rebase into member coordinates and skip members excluded completely when no explicit targets exist.
    assert_eq!(
        rebase_ignores_for_member(
            &dir,
            &ws[1],
            &["packages/alpha/tests/test_bad.py".into()],
            &[],
            false,
        ),
        Some(vec!["tests/test_bad.py".into()])
    );
    assert_eq!(
        rebase_ignores_for_member(&dir, &ws[1], &["packages/alpha".into()], &[], false),
        None
    );
    assert_eq!(
        rebase_ignores_for_member(&dir, &ws[1], &["packages".into()], &[], false),
        None
    );
    // Explicitly naming a member directory overrides `--ignore` for that member.
    assert_eq!(
        rebase_ignores_for_member(&dir, &ws[1], &["packages/alpha".into()], &[], true),
        Some(Vec::new())
    );
    // Explicit target beneath an ignored member or file overrides the ancestor ignore.
    assert_eq!(
        rebase_ignores_for_member(
            &dir,
            &ws[1],
            &["packages/alpha".into(), "packages/alpha/tests".into()],
            &["tests/test_bad.py::test_bad".into()],
            false,
        ),
        Some(Vec::new())
    );
    // Deselecting a whole member directory drops the member cleanly.
    assert_eq!(
        rebase_deselect_for_member(&dir, &ws[1], &["packages/alpha/".into()]),
        None
    );
    assert_eq!(
        rebase_deselect_for_member(&dir, &ws[1], &["packages".into()]),
        None
    );
    assert_eq!(
        rebase_deselect_for_member(&dir, &ws[1], &["packages/a".into()]),
        None
    );
    assert_eq!(
        rebase_deselect_for_member(&dir, &ws[1], &["packages/alpha/tests/".into()]),
        Some(vec!["tests/".into()])
    );
    assert_eq!(
        rebase_deselect_for_member(
            &dir,
            &ws[1],
            &["packages/alpha/tests/test_a.py::test_x".into()]
        ),
        Some(vec!["tests/test_a.py::test_x".into()])
    );
    assert!(member_excluded_by_ignore_globs(
        &dir,
        &ws[1],
        &["packages/alph?".into()],
        false,
        false,
    ));
    assert!(!member_excluded_by_ignore_globs(
        &dir,
        &ws[1],
        &["packages/alph?".into()],
        true,
        false,
    ));
    assert!(!member_excluded_by_ignore_globs(
        &dir,
        &ws[1],
        &["packages/alph?".into()],
        false,
        true,
    ));
    // Basename-only `test_*.py` must not admit `test_resources/helper.py` as a root test.
    let res_dir = std::env::temp_dir().join(format!("ryjin_ws_basename_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&res_dir);
    std::fs::create_dir_all(res_dir.join("packages/alpha/tests")).unwrap();
    std::fs::create_dir_all(res_dir.join("test_resources")).unwrap();
    std::fs::write(
        res_dir.join("pyproject.toml"),
        "[tool.uv.workspace]\nmembers = [\"packages/*\"]\n",
    )
    .unwrap();
    std::fs::write(
        res_dir.join("packages/alpha/pyproject.toml"),
        "[project]\nname = \"alpha\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::write(res_dir.join("test_resources/helper.py"), "X = 1\n").unwrap();
    let ws_res = discover_uv_workspace(&res_dir).unwrap().unwrap();
    assert_eq!(ws_res.len(), 1);
    assert_eq!(ws_res[0].rel_path, "packages/alpha");
    // Explicit root target outside `python_files` still retains the root member.
    std::fs::write(
        res_dir.join("explicit_case.py"),
        "def test_x(): assert True\n",
    )
    .unwrap();
    let ws_exp = discover_uv_workspace_for_run(&res_dir, &["explicit_case.py".into()], &[], None)
        .unwrap()
        .unwrap();
    assert_eq!(ws_exp[0].rel_path, ".");
    let _ = std::fs::remove_dir_all(&res_dir);

    // Excluded directories under `packages` are ignored when routing ancestor directory targets.
    let exc_dir = std::env::temp_dir().join(format!("ryjin_ws_excroute_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&exc_dir);
    std::fs::create_dir_all(exc_dir.join("packages/alpha")).unwrap();
    std::fs::create_dir_all(exc_dir.join("packages/skipme")).unwrap();
    std::fs::create_dir_all(exc_dir.join("tests")).unwrap();
    std::fs::write(
        exc_dir.join("pyproject.toml"),
        "[tool.uv.workspace]\nmembers = [\"packages/*\"]\nexclude = [\"packages/skip-*\"]\n",
    )
    .unwrap();
    std::fs::write(
        exc_dir.join("packages/alpha/pyproject.toml"),
        "[project]\nname = \"alpha\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::create_dir_all(exc_dir.join("packages/skip-a")).unwrap();
    std::fs::write(
        exc_dir.join("packages/skip-a/test_skip.py"),
        "def test_s(): assert False\n",
    )
    .unwrap();
    std::fs::write(
        exc_dir.join("tests/test_root.py"),
        "def test_r(): assert True\n",
    )
    .unwrap();
    let DiscoveredWorkspace {
        members: ws_exc,
        exc_set,
        py_file_pats: py_pats,
    } = discover_uv_workspace_internal(&exc_dir, &[], None, &[], None)
        .unwrap()
        .unwrap();
    assert!(
        ws_exc[0]
            .extra_ignores
            .contains(&"packages/skip-a".to_string()),
        "expected concrete expanded exclude dir in root ignores, got {:?}",
        ws_exc[0].extra_ignores
    );
    assert_eq!(
        route_paths_to_members_with_opts(
            &exc_dir,
            &ws_exc,
            &["packages".into()],
            &exc_set,
            &py_pats
        ),
        vec![(1, Vec::new())]
    );
    assert_eq!(
        route_paths_to_members_detailed(
            &exc_dir,
            &ws_exc,
            &["packages/alpha".into()],
            &exc_set,
            &py_pats
        ),
        vec![(1, Vec::new(), true)]
    );
    let _ = std::fs::remove_dir_all(&exc_dir);
    let _ = std::fs::remove_dir_all(&dir);
}
