use super::*;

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
