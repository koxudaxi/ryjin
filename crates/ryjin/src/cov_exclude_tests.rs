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
    assert_eq!(cov.total_branches, 2);
    assert_eq!(cov.covered_branches, 2);
    assert_eq!(cov.partial_branches, 0);
    assert!(cov.missing_branches.is_empty());
}

#[test]
fn match_case_arcs_originate_from_refutable_case_lines() {
    let src = "\
def kinds(value):
    match value:
        case int() as number:
            return number
        case str():
            return 'text'
        case [first, *_] if first:
            return first
        case _:
            return None
";
    let parsed = heki_ast::parse_module(src).unwrap();
    let li = LineIndex::from_source(src);
    let matcher = ExcludeMatcher::default();
    let full = evaluate_file_branches(
        "m.py".into(),
        parsed.suite(),
        &li,
        src,
        &matcher,
        &[(3, 4), (3, 5), (5, 6), (5, 7), (7, 8), (7, 9)],
    );
    assert_eq!(full.total_branches, 6);
    assert_eq!(full.covered_branches, 6);
    assert_eq!(full.partial_branches, 0);
    assert_eq!(
        full.executed_branches,
        vec![(3, 4), (3, 5), (5, 6), (5, 7), (7, 8), (7, 9)]
    );
    assert!(full.missing_branches.is_empty());

    let partial = evaluate_file_branches(
        "m.py".into(),
        parsed.suite(),
        &li,
        src,
        &matcher,
        &[(3, 5), (5, 7), (7, 8), (7, 10)],
    );
    assert_eq!(partial.total_branches, 6);
    assert_eq!(partial.covered_branches, 4);
    assert_eq!(partial.partial_branches, 2);
    assert_eq!(
        partial.executed_branches,
        vec![(3, 5), (5, 7), (7, 8), (7, 9)]
    );
    assert_eq!(partial.missing_branches, vec![(3, 4), (5, 6)]);
}

#[test]
fn match_case_without_wildcard_and_irrefutable_capture_patterns() {
    let src = "\
def no_wild(v):
    match v:
        case 1:
            return 'one'
        case 2:
            return 'two'
    return 'other'

def end_of_fn(v):
    match v:
        case 1:
            x = 1
        case _ if v > 0:
            x = 2

def irrefutable_capture(v):
    match v:
        case 1:
            return 1
        case other:
            return other

def irrefutable_or(v):
    match v:
        case 1 | _:
            return 1
";
    let parsed = heki_ast::parse_module(src).unwrap();
    let li = LineIndex::from_source(src);
    let matcher = ExcludeMatcher::default();
    let cov = evaluate_file_branches(
        "m.py".into(),
        parsed.suite(),
        &li,
        src,
        &matcher,
        &[
            (3, 4),
            (3, 5),
            (5, 6),
            (5, 7),
            (11, 12),
            (11, 13),
            (13, 14),
            (13, -9),
            (18, 19),
            (18, 20),
        ],
    );
    assert_eq!(cov.total_branches, 10);
    assert_eq!(cov.covered_branches, 10);
    assert_eq!(cov.partial_branches, 0);
    assert_eq!(
        cov.executed_branches,
        vec![
            (3, 4),
            (3, 5),
            (5, 6),
            (5, 7),
            (11, 12),
            (11, 13),
            (13, -9),
            (13, 14),
            (18, 19),
            (18, 20),
        ]
    );
    assert!(cov.missing_branches.is_empty());
}

#[test]
fn inner_genexpr_negative_exit_does_not_cover_enclosing_function_exit() {
    let src = "\
def show_warning(checks):
    if all(check() for check in checks):
        return 1
";
    let parsed = heki_ast::parse_module(src).unwrap();
    let li = LineIndex::from_source(src);
    let matcher = ExcludeMatcher::default();
    let cov = evaluate_file_branches(
        "m.py".into(),
        parsed.suite(),
        &li,
        src,
        &matcher,
        &[(2, -2), (2, 3)],
    );
    assert_eq!(cov.total_branches, 2);
    assert_eq!(cov.covered_branches, 1);
    assert_eq!(cov.partial_branches, 1);
    assert_eq!(cov.executed_branches, vec![(2, 3)]);
    assert_eq!(cov.missing_branches, vec![(2, -1)]);

    let cov_both = evaluate_file_branches(
        "m.py".into(),
        parsed.suite(),
        &li,
        src,
        &matcher,
        &[(2, -2), (2, 3), (2, -1)],
    );
    assert_eq!(cov_both.covered_branches, 2);
    assert!(cov_both.missing_branches.is_empty());
}

#[test]
fn match_header_no_branch_does_not_excuse_case_decisions() {
    let src = "\
def f(x):
    match x:  # pragma: no branch
        case 1:
            return 1
        case _:
            return 2
";
    let parsed = heki_ast::parse_module(src).unwrap();
    let li = LineIndex::from_source(src);
    let matcher = ExcludeMatcher::default();
    let cov = evaluate_file_branches("m.py".into(), parsed.suite(), &li, src, &matcher, &[(3, 4)]);
    assert_eq!(cov.total_branches, 2);
    assert_eq!(cov.covered_branches, 1);
    assert_eq!(cov.partial_branches, 1);
    assert_eq!(cov.missing_branches, vec![(3, 5)]);
}
