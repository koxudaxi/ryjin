# Getting Started

This page runs ryjin on an existing `pytest` or `unittest` repository, explains warm daemon and
cold CI modes, and shows how to enable coverage, affected-test selection, sharding, and random
ordering.

## Run your suite

From the root of a project that already has `pytest` installed:

```console
$ uvx ryjin
```

When no subcommand is specified, ryjin routes straight to `ryjin run`, uses all available CPU cores
by default (`-n auto`), and streams live `pytest`-style progress (`--progress=auto|always|never`,
`--no-progress`, `-q`). Progress is automatically suppressed under `--llm`. You can pass standard
`pytest` paths and expressions directly:

```console
$ ryjin tests/
$ ryjin -k "checkout and not slow" -m "not integration"
$ ryjin -n auto
$ ryjin --root /path/to/repo tests/unit
```

On the first run, ryjin starts a persistent warm daemon for the repository and interpreter pair.
Subsequent runs stat-check tracked first-party `.py` files (including root `conftest.py` and
flat-layout modules) and pytest config files, evicting dirty modules and cached plans
automatically.

## Choose warm or cold mode

| Mode | Command | When to use |
| --- | --- | --- |
| Warm (default) | `ryjin -n auto` | Local development and coding-agent loops; reuses pre-imported workers across runs |
| Cold | `ryjin --cold -n auto` | CI jobs and clean one-shot runs; skips starting or reusing the daemon |

Manage the persistent daemon explicitly with `ryjin daemon`:

```console
$ ryjin daemon status
$ ryjin daemon start --python .venv/bin/python
$ ryjin daemon stop
```

On Linux and macOS the daemon communicates over a Unix Domain Socket. On Windows (or when
`RYJIN_DAEMON_TRANSPORT=tcp` is set), it uses authenticated loopback TCP (`127.0.0.1`) with a
per-daemon secret token.

## Inspect before running

Use `collect`, `doctor`, and `plan` to inspect a repository without executing test code:

```console
$ ryjin collect tests/
$ ryjin doctor
$ ryjin plan -n 4 --shard 1/4
```

- `ryjin collect` performs zero-import parallel static AST discovery of test definitions, static
  Cartesian `parametrize` counts, fixtures, and isolation classifications.
- `ryjin doctor` reports zero-assert test files, module-global mutations, OS-process-global
  mutations (`os.umask`, `os.chdir`, `monkeypatch.setenv`, `pytester`), single-phase C-extensions,
  and fixed-port session fixtures, and emits `recommended_backend` (`"subinterp"` or `"fork"`) in
  `--json` output.
- `ryjin plan` previews the selected `backend`, 3-valued static `-k`/`-m` filter pruning counts,
  and duration-weighted shard buckets.

## Coverage

Enable `sys.monitoring` coverage (`COVERAGE_TOOL_ID = 1`) with `--cov`:

```console
$ ryjin -n auto --cov
$ ryjin -n auto --cov=src/pkg --cov-report=term-missing --cov-report=xml:coverage.xml
$ ryjin -n auto --cov --cov-report=lcov:coverage.lcov --cov-report=json:coverage.json
$ ryjin -n auto --cov --cov-fail-under 85
$ ryjin -n auto --diff-cov --diff-cov-fail-under 90
$ ryjin --durations 10 --durations-min 0.01
```

ryjin computes executable lines in parallel with `heki_ast` and `rayon` and renders `term`,
`term-missing`, `xml`, `lcov`, and `json` reports. `--diff-cov` intersects `git diff -U0` hunks
with executable lines and emits compact `diff_cov_pct`, `diff_cov_lines`, and `diff_cov_missing`
fields under `--llm`. When `--cov-fail-under` or `--diff-cov-fail-under` is not met and all tests
passed, ryjin exits with `2`. In `[tool.uv.workspace]` monorepos, ryjin runs each member in
isolation (preventing `sys.path` / `sys.modules` collisions) and aggregates coverage, durations,
JUnit XML, CTRF, and `--llm` summaries into a single report.

## Affected tests and semantic early cutoff

Pass modified files or a Git revision to `--affected` (or omit arguments to inspect working-tree,
staged, and untracked changes):

```console
$ ryjin --affected src/pkg/pricing.py
$ ryjin --affected origin/main
$ ryjin --affected
$ ryjin affected --changed src/pkg/pricing.py --json
```

When `pyproject.toml`, `pytest.ini`, `.pytest.ini`, `tox.ini`, `setup.cfg`, root `conftest.py`, a
deleted `.py` file, or a non-Markdown file under `tests/` / `testing/` changes, ryjin skips early
cutoff and conservatively runs the full suite. Files referencing `getsource`, `getsourcelines`,
`linecache`, `f_lineno`, or `co_firstlineno` also bypass comment/whitespace hash normalization.

For staged-file checks on every commit, use
[`koxudaxi/ryjin-pre-commit`](https://github.com/koxudaxi/ryjin-pre-commit) (it runs
`ryjin --affected` and exits `0` on semantic early cutoff or zero affected tests, while preferring
your project's `./.venv` over pre-commit's isolated environment):

```yaml
repos:
  - repo: https://github.com/koxudaxi/ryjin-pre-commit
    rev: v0.5.10
    hooks:
      - id: ryjin
```

## Snapshot testing

Use the zero-dependency built-in `from ryjin import snapshot` helper:

```python
from ryjin import snapshot

def test_payload() -> None:
    assert {"ok": [1, 2]} == snapshot()
```

Run `ryjin --snapshot-update -n auto` to populate or update expectations atomically via
`heki_ast` (reverse byte-offset patching). If a loop or `parametrize` records multiple distinct
values for the same `snapshot()` call in one run, ryjin reports a conflict and leaves the source
file untouched.

For projects using third-party [inline-snapshot](https://15r10nk.github.io/inline-snapshot/) (a
Python plugin that writes assertion expectations inline inside test source files), ryjin skips
loading `inline_snapshot.pytest_plugin` when no empty `snapshot()` call and no active
`--inline-snapshot` reporting/mutating mode is present (keeping the direct call fast path active),
groups tests by file with serialized `pytest_sessionfinish` write-backs for `create`/`fix`/`update`,
and forwards `review` directly to single-process `pytest`. When `syrupy` is installed, `--snapshot-update`,
`--snapshot-warn-unused`, and `--snapshot-details` are forwarded alongside built-in
`ryjin.snapshot`, grouping tests by parent directory with serialized write-backs during updates.

## Fail-fast and last-failed reruns

Stop early on broken builds with `-x` / `--maxfail`, and iterate quickly on failures using
`pytest`-compatible `.pytest_cache/v/cache/lastfailed` state:

```console
$ ryjin -x
$ ryjin --maxfail 3
$ ryjin --lf
$ ryjin --ff
$ ryjin --lf --lfnf none
$ ryjin --cache-clear
```

## CI reports, retries, and environment files

Emit parallel-safe CI reports aggregated by the Rust supervisor (including valid empty reports on
semantic early cutoff):

```console
$ ryjin --cold -n auto --junitxml=junit.xml --ctrf=ctrf.json -o junit_suite_name=ci
```

Retry flaky tests without `pytest-rerunfailures` using `--reruns`, `--reruns-delay`,
`--only-rerun`, or `@pytest.mark.flaky(reruns=2, reruns_delay=0.1, condition=...)`:

```console
$ ryjin --reruns 2 --reruns-delay 0.1 --only-rerun TimeoutError
```

`pytest-env` (`env`) and `pytest-dotenv` (`env_files`, `env_override_existing_values`) entries in
`pyproject.toml`, `pytest.ini`, `.pytest.ini`, `tox.ini`, or `setup.cfg` are applied in the parent
host before launching workers. Edits to `.env` or `.env.*` trigger full-suite fallback under
`--affected` and restore removed keys in the warm daemon.

Before running any Python worker, ryjin computes a semantic AST hash for each edited file. If only
non-runtime elements changed (such as comments, dead `if TYPE_CHECKING:` blocks proven unmutated,
or docstrings when `doctest` and `__doc__` are unused), ryjin triggers a semantic early cutoff and
exits immediately with `0` passed and `0` failed. Class-field annotations and function signature
annotations are never erased.

Otherwise, ryjin computes the transitive reverse-import closure using `heki_semantic` and
`heki_env` unioned with dynamic edges saved in `.ryjin_cache/dyn_reach_v1.json`.

See [Soundness guarantees and static analysis boundaries](architecture.md#soundness-guarantees-and-static-analysis-boundaries)
for how dynamic imports, external data files, line-number introspection, and C-extension process
state are handled. For CI merge gates, run the full suite with `ryjin --cold -n auto --cov`.

## Sharding, timeouts, and randomization

```console
$ ryjin --cold -n 2 --shard 1/4
$ ryjin --cold -n 2 --splits 4 --group 1
$ ryjin --timeout 30 tests/
$ ryjin --randomly-seed 42 tests/
```

- `--shard M/N` (and its `pytest-split` alias `--splits N --group M`) balances test files across CI
  jobs using fixture-scope grouping and duration-weighted sharding backed by
  `.ryjin_cache/durations_v1.json`.
- `--timeout SEC` enforces a hard wall-clock limit in the Rust supervisor.
- `--randomly-seed` accepts an integer seed, `last`, or `default`, shuffling while keeping stateful
  module-ordered files intact.

## Compatibility and passthrough

ryjin handles standard `pytest` flags natively (`-k`, `-m`, `-n`, `--ignore`, `-o`, `-W`, `-q`,
`-v`, `-x`, `--exitfirst`, `--maxfail`, `--lf`, `--ff`, `--lfnf`, `--cache-clear`, `--junitxml`,
`--tb`, `--color`). When you pass `--pdb`, `--trace`, `-s`, `--capture=*`, `--doctest-*`,
`--collect-only`, `--nf`, `--sw`, `-p`, IDE runners (`vscode_pytest`, `_jb_pytest_runner.py`), or
any unknown third-party plugin flag, ryjin forwards the invocation transparently to single-process
`pytest`.

## Verify parity with pytest

Use the bundled differential oracle to confirm exact pass/fail/skip parity against upstream
`pytest`:

```console
$ python3 scripts/diff_oracle.py --ryjin target/release/ryjin --repo /path/to/repo
```
