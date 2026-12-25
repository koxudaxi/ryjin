//! Inherit `[tool.ruff]` `exclude` and `extend-exclude` entries from `pyproject.toml` when the
//! heki configuration does not explicitly override `exclude`.

use crate::HekiConfig;

/// Append valid `[tool.ruff]` `exclude` and `extend-exclude` patterns from `pyproject` to
/// `config.extend_exclude` when `config.exclude` is unset.
pub(crate) fn inherit_excludes(config: &mut HekiConfig, pyproject: &toml::Table) {
    if config.exclude.is_some() {
        return;
    }
    let Some(ruff) = pyproject
        .get("tool")
        .and_then(toml::Value::as_table)
        .and_then(|tool| tool.get("ruff"))
        .and_then(toml::Value::as_table)
    else {
        return;
    };
    for key in ["exclude", "extend-exclude"] {
        let Some(entries) = ruff.get(key).and_then(toml::Value::as_array) else {
            continue;
        };
        for raw in entries.iter().filter_map(toml::Value::as_str) {
            let Some(pattern) = normalize_exclude(raw) else {
                continue;
            };
            if !config.extend_exclude.iter().any(|e| e == &pattern) {
                config.extend_exclude.push(pattern);
            }
        }
    }
}

/// Normalize a Ruff exclude pattern for heki's glob matcher, dropping empty or unsupported
/// patterns so another tool's syntax never breaks heki configuration loading.
///
/// In Ruff, a trailing slash (`generated/`, `tests/functional/`) anchors the pattern to the
/// project root rather than matching any nested component; prefixing `./` preserves that anchoring
/// in heki's exclude matcher.
fn normalize_exclude(raw: &str) -> Option<String> {
    let trimmed = raw.trim_end_matches('/');
    let body = trimmed.strip_prefix("./").unwrap_or(trimmed);
    if body.is_empty() || body == "." {
        return None;
    }
    let below = format!("{body}/**");
    let mut set = globset::GlobSetBuilder::new();
    if crate::glob::add_to_set(&mut set, body).is_err()
        || crate::glob::add_to_set(&mut set, &below).is_err()
        || set.build().is_err()
    {
        return None;
    }
    if raw.ends_with('/')
        && !trimmed.starts_with("./")
        && !trimmed.starts_with('/')
        && !trimmed.starts_with("**/")
    {
        Some(format!("./{trimmed}"))
    } else {
        Some(trimmed.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use crate::ConfigLayout;
    use std::path::Path;

    #[test]
    fn inherits_ruff_exclude_and_extend_exclude_from_pyproject() {
        let toml = r#"
[tool.ruff]
exclude = ["tests/functional/", "vendor", "**/fixtures/"]
extend-exclude = ["generated", "vendor"]
"#;
        let cfg = ConfigLayout::PyProject
            .parse(Path::new("pyproject.toml"), toml, Path::new("."))
            .unwrap();
        assert_eq!(cfg.exclude, None);
        assert_eq!(
            cfg.extend_exclude,
            vec!["./tests/functional", "vendor", "**/fixtures", "generated"]
        );
    }

    #[test]
    fn explicit_heki_exclude_overrides_ruff_excludes() {
        let toml = r#"
[tool.ruff]
exclude = ["tests/functional"]
extend-exclude = ["generated"]

[tool.heki]
exclude = ["custom"]
"#;
        let cfg = ConfigLayout::PyProject
            .parse(Path::new("pyproject.toml"), toml, Path::new("."))
            .unwrap();
        assert_eq!(cfg.exclude, Some(vec!["custom".to_owned()]));
        assert!(cfg.extend_exclude.is_empty());
    }

    #[test]
    fn combines_heki_extend_exclude_with_ruff_excludes_without_duplicates() {
        let toml = r#"
[tool.ruff]
exclude = ["tests/functional", "generated"]

[tool.heki]
extend-exclude = ["generated", "scripts"]
"#;
        let cfg = ConfigLayout::PyProject
            .parse(Path::new("pyproject.toml"), toml, Path::new("."))
            .unwrap();
        assert_eq!(
            cfg.extend_exclude,
            vec!["generated", "scripts", "tests/functional"]
        );
    }

    #[test]
    fn skips_malformed_and_empty_ruff_exclude_entries() {
        let toml = r#"
[tool.ruff]
exclude = ["", "/", "./", "[unclosed", 42, "ok_dir/"]
extend-exclude = "not-an-array"
"#;
        let cfg = ConfigLayout::PyProject
            .parse(Path::new("pyproject.toml"), toml, Path::new("."))
            .unwrap();
        assert_eq!(cfg.extend_exclude, vec!["./ok_dir"]);
    }

    #[test]
    fn top_level_heki_toml_inherits_ruff_excludes_from_root_pyproject() {
        let dir = std::env::temp_dir().join(format!("heki_ruff_inherit_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("pyproject.toml"),
            "[tool.ruff]\nextend-exclude = [\"tests/fixtures/\"]\n",
        )
        .unwrap();
        let heki_toml = dir.join("heki.toml");
        let cfg = ConfigLayout::TopLevel
            .parse(&heki_toml, "extend-exclude = [\"build_out\"]\n", &dir)
            .unwrap();
        assert_eq!(cfg.extend_exclude, vec!["build_out", "./tests/fixtures"]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
