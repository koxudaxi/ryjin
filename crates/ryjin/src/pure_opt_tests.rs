use super::*;

#[test]
fn test_kleene_3_valued_negation_and_pushdown() {
    let expr = parse_filter_expr("not stress").unwrap();
    let res = expr.eval3(&|a| {
        if a == "stress" {
            KBool::True
        } else {
            KBool::Unknown
        }
    });
    assert_eq!(res, KBool::False);

    // When `stress` is not statically present on a parametrized test -> Unknown (never falsely pruned!)
    let res_unk = expr.eval3(&|_| KBool::Unknown);
    assert_eq!(res_unk, KBool::Unknown);

    // Compound expression: `(not property) and (not slow)`
    let compound = parse_filter_expr("(not property) and (not slow)").unwrap();
    assert_eq!(
        compound.eval3(&|a| if a == "property" {
            KBool::True
        } else {
            KBool::Unknown
        }),
        KBool::False
    );
}

#[test]
fn test_gss_partition_completeness() {
    for total in [0, 1, 17, 100, 577, 5000] {
        let parts = gss_partition_lengths(total, 4);
        assert_eq!(parts.iter().sum::<usize>(), total);
        assert!(parts.iter().all(|&c| (1..=32).contains(&c)));
    }
}

#[test]
fn test_zero_assert_audit() {
    let no_assert = parse_module("def test_ok():\n    assert_output(x, y)\n").unwrap();
    assert!(!stmt_contains_assert(no_assert.suite()));

    let with_assert =
        parse_module("def test_fail():\n    if flag:\n        assert x == 1\n").unwrap();
    assert!(stmt_contains_assert(with_assert.suite()));
}

#[test]
fn test_semantic_ast_early_cutoff_invariance_and_sensitivity() {
    let base = r#"
"""Module doc."""
from typing import TYPE_CHECKING
from pydantic import BaseModel

if TYPE_CHECKING:
    import dead_typing_only

class Item(BaseModel):
    price: float = 1.0

def calc(x: int) -> float:
    """Func doc."""
    tmp: float = x + 1.0  # comment
    return tmp
"#;
    let h0 = semantic_hash_source(base).unwrap();

    // Semantic-invariant edits (comments, docstrings, parens, top-level TYPE_CHECKING).
    assert_eq!(
        h0,
        semantic_hash_source(&base.replace("# comment", "# edited\n")).unwrap()
    );
    assert_eq!(
        h0,
        semantic_hash_source(&base.replace("Func doc.", "Changed docstring")).unwrap()
    );
    assert_eq!(
        h0,
        semantic_hash_source(&base.replace("x + 1.0", "(x + 1.0)")).unwrap()
    );
    assert_eq!(
        h0,
        semantic_hash_source(&base.replace("dead_typing_only", "other_type_mod")).unwrap()
    );

    // Runtime, annotation, and signature sensitive edits (conservative hash change).
    assert_ne!(
        h0,
        semantic_hash_source(&base.replace("tmp: float = x + 1.0", "tmp = x + 1.0")).unwrap()
    );
    assert_ne!(
        h0,
        semantic_hash_source(&base.replace("1.0", "2.0")).unwrap()
    );
    assert_ne!(h0, semantic_hash_source(&base.replace("+", "-")).unwrap());
    assert_ne!(
        h0,
        semantic_hash_source(&base.replace("price: float", "price: int")).unwrap()
    );
    assert_ne!(
        h0,
        semantic_hash_source(&base.replace("x: int", "x: str")).unwrap()
    );
}

#[test]
fn test_semantic_hash_preserves_comments_for_source_introspection() {
    let with_lines = "import inspect\ndef target():\n    return inspect.getsourcelines(target)\n";
    let with_comment = "import inspect\n# shifted line\ndef target():\n    return inspect.getsourcelines(target)\n";
    assert_ne!(
        semantic_hash_source(with_lines).unwrap(),
        semantic_hash_source(with_comment).unwrap()
    );

    let with_lineno = "def current(frame):\n    return frame.f_lineno\n";
    let with_blank = "def current(frame):\n\n    return frame.f_lineno\n";
    assert_ne!(
        semantic_hash_source(with_lineno).unwrap(),
        semantic_hash_source(with_blank).unwrap()
    );
}

#[test]
fn test_hazard_flags_detect_env_and_sys_modules_mutations() {
    let check = |src: &str| {
        let parsed = parse_module(src).unwrap();
        classify_hazard_flags(src, Some(&parsed))
    };

    // Read-only accesses and dict unpacking do not lock or force fork isolation.
    assert_eq!(
        check(
            "import os, sys\ndef test_ro():\n    v = os.environ.get('K')\n    _ = os.environ['K']\n    copy = {**os.environ}\n    assert 'm' in sys.modules and v and copy\n"
        ),
        (false, false)
    );
    // Subprocess-decorated functions stay isolated from the worker process.
    assert_eq!(
        check("import os\n@run_in_subprocess\ndef test_sub():\n    os.environ['K'] = '1'\n"),
        (false, false)
    );
    // Direct os.environ subscript, augmented union, and method/dunder mutations set both flags.
    for src in [
        "import os\ndef test_w():\n    os.environ['K'] = '1'\n",
        "import os\ndef test_d():\n    del os.environ['K']\n",
        "import os\ndef test_or():\n    os.environ |= {'K': '1'}\n",
        "import os\ndef test_si():\n    os.environ.__setitem__('K', '1')\n",
        "import os\ndef test_di():\n    os.environ.__delitem__('K')\n",
        "import os\ndef test_ior():\n    os.environ.__ior__({'K': '1'})\n",
        "from os import environ as env\ndef test_a():\n    env['K'] = '1'\n",
        "import os as o\ndef test_m():\n    o.environ.pop('K', None)\n",
    ] {
        assert_eq!(check(src), (true, true), "failed for:\n{src}");
    }
    // sys.modules mutations lock ordering without forcing fork isolation.
    for src in [
        "import sys\ndef test_w():\n    sys.modules['m'] = object()\n",
        "import sys\ndef test_d():\n    del sys.modules['m']\n",
        "import sys\ndef test_or():\n    sys.modules |= {'m': object()}\n",
        "import sys\ndef test_di():\n    sys.modules.__delitem__('m')\n",
        "import sys\ndef test_p():\n    sys.modules.pop('m', None)\n",
        "from sys import modules as mods\ndef test_a():\n    mods.setdefault('m', object())\n",
        "import sys\ndef test_unbalanced(name):\n    sys.modules[name] = object()\n",
        "import sys\ndef test_unpaired_pop(name):\n    sys.modules.pop(name, None)\n",
        "import sys\ndef test_mismatched_keys(k1, k2):\n    sys.modules[k1] = object()\n    sys.modules.pop(k2, None)\n",
        "import sys\ndef test_pop_before_write(k):\n    try:\n        pass\n    finally:\n        sys.modules.pop(k, None)\n    sys.modules[k] = object()\n",
        "import sys\ndef test_lit_paired():\n    sys.modules['m'] = object()\n    sys.modules.pop('m', None)\n",
        "import sys\nk = 'dyn'\nsys.modules[k] = object()\n",
    ] {
        assert_eq!(check(src), (false, true), "failed for:\n{src}");
    }
    // Balanced dynamic-key sys.modules writes with cleanup and finally-block dynamic pops stay splittable.
    for src in [
        "import sys\ndef test_balanced(name):\n    sys.modules[name] = object()\n    sys.modules.pop(name, None)\n",
        "import sys\ndef test_nested_balanced(names):\n    def populate():\n        for n in names:\n            sys.modules[n] = object()\n    try:\n        populate()\n    finally:\n        for n in names:\n            sys.modules.pop(n, None)\n",
        "import sys\ndef test_finally_cleanup(pkg):\n    try:\n        pass\n    finally:\n        sys.modules.pop(pkg, None)\n",
    ] {
        assert_eq!(check(src), (false, false), "failed for:\n{src}");
    }
}
