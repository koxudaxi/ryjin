use super::*;

#[test]
fn default_exclude_matcher_handles_standard_coverage_patterns() {
    let m = ExcludeMatcher::default();
    assert!(m.is_excluded("    x = 1  # pragma: no cover"));
    assert!(m.is_excluded("    x = 1  # pragma: NO COVER"));
    assert!(m.is_excluded("    x = 1  # pragma: nocover"));
    assert!(m.is_excluded("if TYPE_CHECKING:"));
    assert!(m.is_excluded("if typing.TYPE_CHECKING:"));
    assert!(m.is_excluded("if t.TYPE_CHECKING:"));
    assert!(m.is_excluded("@overload"));
    assert!(m.is_excluded("@typing.overload"));
    assert!(m.is_excluded("@t.overload"));
    assert!(!m.is_excluded("    raise NotImplementedError('todo')"));
    assert!(m.is_excluded("    ...   "));
    assert!(m.is_excluded(r#"if __name__ == "__main__":"#));
    assert!(m.is_excluded("if __name__ == '__main__':"));
    assert!(!m.is_excluded("    return x + 1"));
    assert!(!m.is_excluded("def foo(): ..."));
}

#[test]
fn custom_regex_features_work() {
    let m = ExcludeMatcher::new(&[
        r"def __repr__".into(),
        r"class .*\bProtocol\):".into(),
        r"(?i)debug_only\d{1,3}".into(),
        r"if [^0] == 1:".into(),
    ]);
    assert!(m.is_excluded("    def __repr__(self) -> str:"));
    assert!(m.is_excluded("class Foo(typing.Protocol):"));
    assert!(!m.is_excluded("class Foo(MyProtocol):"));
    assert!(m.is_excluded("if DEBUG_ONLY42:"));
    assert!(m.is_excluded("if 2 == 1:"));
    assert!(!m.is_excluded("if 0 == 1:"));
}

#[test]
fn multiline_if_internal_header_arc_does_not_cover_false_branch() {
    let src = "def f(x):\n    if (\n        x > 0\n        and x < 3\n    ):\n        return 1\n    return 2\n";
    let parsed = heki_ast::parse_module(src).unwrap();
    let li = LineIndex::from_source(src);
    let matcher = ExcludeMatcher::default();
    let cov = evaluate_file_branches(
        "m.py".into(),
        parsed.suite(),
        &li,
        src,
        &matcher,
        &[(3, 4), (4, 6)],
    );
    assert_eq!(cov.total_branches, 2);
    assert_eq!(cov.covered_branches, 1);
    assert_eq!(cov.partial_branches, 1);
    assert_eq!(cov.missing_branches, vec![(2, 7)]);
}

#[test]
fn pragma_no_branch_skips_partial_branch_decision() {
    let src = "def f(x):\n    if x:  # pragma: no branch\n        return 1\n    return 2\n";
    let parsed = heki_ast::parse_module(src).unwrap();
    let li = LineIndex::from_source(src);
    let matcher = ExcludeMatcher::default();
    let cov = evaluate_file_branches("m.py".into(), parsed.suite(), &li, src, &matcher, &[(2, 3)]);
    assert_eq!(cov.total_branches, 0);
    assert_eq!(cov.partial_branches, 0);
    assert!(cov.missing_branches.is_empty());
}
