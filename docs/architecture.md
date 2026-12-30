# Architecture

ryjin splits static planning from Python test execution: Rust handles file discovery, AST pruning,
dependency graphs, coverage aggregation, scheduling, and daemon supervision; Python hosts only the
runtime test protocol inside isolated workers.

## Crate and package layout

| Path | Responsibility |
| --- | --- |
| `crates/ryjin/src/main.rs` | Top-level CLI dispatching subcommands and omitted-`run` pytest invocations |
| `crates/ryjin/src/cli.rs` | Argv normalization, pytest-compatible flag parser (`-x`/`--maxfail`, `--lf`/`--ff`/`--lfnf`/`--cache-clear`), sharding, and passthrough detection |
| `crates/ryjin/src/lastfailed.rs` | `.pytest_cache/v/cache/lastfailed` read/write interop for `--lf`, `--ff`, `--lfnf`, and `--cache-clear` |
| `crates/ryjin/src/prefetch.rs` | Concurrent cold `.pyc` page-cache prefetching ahead of worker imports |
| `crates/ryjin/src/pure_opt.rs` | 3-valued static `-k`/`-m` filter, zero-`assert` audit, OS-global routing, chunk sizing, and semantic early cutoff |
| `crates/ryjin/src/semantic_hazards.rs` | Shared target Python version resolution, alias-aware AST hazard flags (`ModuleHazardFlags`), `module_init_fp` hashing, and fail-closed `if TYPE_CHECKING:` pruning checks |
| `crates/ryjin/src/fixture_usage.rs` | Unified pytest fixture definition (`@pytest.fixture(name=...)`) and usage extraction (`usefixtures`, `pytestmark`, `getfixturevalue`, `pytest_plugins`) |
| `crates/ryjin/src/collector.rs` | Zero-import parallel static AST test, fixture, and Cartesian `parametrize` collector |
| `crates/ryjin/src/affected.rs` | Transitive reverse-import closure (`src`-layout, flat-layout, `conftest.py`) unioned with dynamic edges |
| `crates/ryjin/src/coverage.rs` | Parallel `heki_ast` + `rayon` executable-line analysis and report renderers (`term`, `term-missing`, `xml`, `lcov`, `json`) |
| `crates/ryjin/src/diff_cov.rs` | Unified `git diff -U0` changed-line coverage intersection and `--diff-cov-fail-under` gating |
| `crates/ryjin/src/durations.rs` | Slowest `setup` / `call` / `teardown` phase duration sorting and formatting (`--durations` / `--durations-min`) |
| `crates/ryjin/src/uv_workspace.rs` | `[tool.uv.workspace]` member discovery, isolated per-member execution, dependency propagation, and unified report aggregation |
| `crates/ryjin/src/daemon.rs` | Cross-OS warm daemon supervisor (UDS on POSIX, authenticated loopback TCP on Windows), cold runner, and passthrough |
| `crates/ryjin/src/doctor.rs` | Static repository audit (`ryjin doctor`) and shard visualizer (`ryjin plan`) |
| `crates/ryjin/src/watch.rs` | `notify`-based file watcher with debounced semantic early cutoff and `--dap` integration |
| `crates/ryjin/src/dev.rs` | `ryjin dev --cmd` supervisor and `ryjin attach` (`PEP 768` + loopback fallback) |
| `crates/ryjin/src/` (worker host) | Embedded Python worker host supporting the sub-interpreter backend, fork backend, and in-process serial fallback |
| `python/ryjin/` | Companion wheel package exposing `find_ryjin_binary()` and `ryjin.pydantic_ai.RyjinCapability` |
| `heki_ast` | External `heki` parser crate (`v0.43.2`); sole crate permitted to depend on `ruff_python_*` |
| `heki_env` | External `heki` environment and config crate (`v0.43.2`, `default-features = false`) |
| `heki_semantic` | External `heki` semantic analysis crate (`v0.43.2`) |

## Workspace invariants

- `unsafe_code = "forbid"` applies across the entire Cargo workspace.
- `crates/ryjin` never depends on `heki_effect`.
- Only `heki_ast` depends on `ruff_python_parser`, `ruff_python_ast`, or `ruff_text_size`.
- External `heki_ast`, `heki_env` (`default-features = false`), and `heki_semantic` are consumed
  directly from `https://github.com/koxudaxi/heki` at tag `v0.43.2` (never vendored under
  `crates/heki_*`), while root `Cargo.toml`, `crates/ryjin`, `pyproject.toml`, `Cargo.lock`, and
  `python/ryjin/__init__.py` carry the ryjin release version.
- Python interpreter paths are normalized with `std::path::absolute`, never `Path::canonicalize`,
  so `.venv/bin/python` symlinks stay intact and CPython keeps `pyvenv.cfg`.
- `perform_collect()` / `pytest_collection` runs at most once per `pytest.Session`.
- **Fail-closed static analysis boundaries**:
  - Static planners and caches never hardcode third-party framework names to guess purity or
    routing behavior.
  - `ModuleHazardFlags == 0` never authorizes skipping a test execution; it only informs sound
    isolation routing, replay fingerprinting, and early-cutoff guards.
  - Fork servers never pre-import first-party application modules ahead of `os.fork()`, preventing
    stale first-party state or duplicate import-time side effects across workers.

## Execution backends

1. **Sub-interpreter backend (`subinterp`, `PEP 734` `concurrent.interpreters`)**: Auto-selected
   on Python 3.14+ (both standard GIL and free-threaded `3.14t`). Each worker runs in an isolated
   interpreter created with `_interpreters.new_config("isolated", allow_daemon_threads=True)` and
   `-p no:faulthandler`, with `gc.freeze = lambda: None` guarded, serialized startup imports
   (`i0` before `i1..i_{W-1}`), CLI filters forwarded to every worker, and custom
   `pytest_sessionfinish` hooks run sequentially after worker threads join.
2. **Fork backend (`fork`, copy-on-write `fork` / in-process serial fallback)**: Used on Python
   3.11-3.13, when a single-phase C-extension raises `ImportError` inside a sub-interpreter, or
   when `heki_ast` statically detects OS-process-global mutations (`os.umask`, `os.chdir`,
   `monkeypatch.setenv`, `pytester`). Enforces thread-count guards before `os.fork()`, keeps
   CPython GC untouched across collection and fork, opens `flock` descriptors after fork, checks
   every child exit status and result file, distributes non-autouse session fixtures across workers
   (pinning only fixed-port server fixtures to Worker 0), preserves session fixtures across
   scheduling-unit boundaries via lookahead `nextitem` / `teardown_exact(sess)`, and scrubs
   `PYTEST_XDIST_WORKER` for `pytester` items.
3. **Single-process passthrough**: Interactive flags (`--pdb`, `-s`, IDE runners) and unknown
   third-party flags execute directly under single-process `pytest`.

## Semantic early cutoff soundness gates

The semantic AST hash only erases elements proven unobservable at runtime:

1. Class-body field annotations (used by Pydantic and `@dataclass`) and function signature
   annotations (used by FastAPI and `inspect.signature`) are never erased.
2. Dead `if TYPE_CHECKING:` blocks are erased only when `TYPE_CHECKING` (or its `typing` alias) is
   imported at module top level and never rebound or mutated anywhere in the module.
3. Docstrings are erased only when `doctest` is inactive and `__doc__` / `doctest` is unreferenced.
4. Files referencing source or line-number introspection (`getsource`, `getsourcelines`, `linecache`,
   `f_lineno`, or `co_firstlineno`) fall back to raw source-byte hashing so comment or blank-line
   shifts cannot cause a false early cutoff.

## Soundness guarantees and static analysis boundaries

Standard test runs (`ryjin` and `ryjin -n auto --cov`) do not rely on static purity or side-effect
inference to skip isolation or execute tests optimistically. `ryjin` intentionally never depends on
`heki_effect`: Python's dynamic dispatch and C extensions make complete static side-effect
analysis undecidable, so `ryjin` uses only `heki_ast`, `heki_env`, and `heki_semantic` for syntax
and module-resolution facts.

- **Heap-isolated workers by default**: Both Python 3.14+ `PEP 734` sub-interpreters (`subinterp`)
  and Python 3.11-3.13 copy-on-write `fork` workers give each worker an isolated object heap and
  `sys.modules`, preventing cross-worker memory races when code mutates globals or singletons.
- **3-valued static `-k` / `-m` filtering (`True` / `False` / `Unknown`)**: Whenever `conftest.py`
  hooks, dynamic markers, or parametrized IDs could alter selection, the file evaluates to `Unknown`
  and is imported and filtered by `pytest`. Only files proven `False` are skipped.
- **Runtime hook inspection before direct calls**: The direct call fast path (including pure
  synchronous `scope="function"` fixtures, `tmp_path`, pure non-generator `scope="session"`
  `autouse` fixtures, and function-scoped `asyncio` tests via a per-worker `asyncio.Runner` with
  fresh `contextvars.Context()` and pending-task drain) activates only after post-collection
  runtime hook inspection confirms no non-builtin hook or wrapper (other than `anyio.pytest_plugin`
  and `pytest_asyncio.plugin` execution hooks) is registered and all item parameters resolve to
  direct identity projections. `trio`, async generator fixtures, custom `loop_scope`,
  `function`/`class`/`module` `autouse` fixtures, `unittest.TestCase`, and custom plugins always
  run through the standard `pytest_runtest_protocol`.
- **Clean background prewarming without partial `sys.modules` eviction**: When the warm daemon
  detects file edits while idle, it tears down stale state cleanly (full coordinator eviction, never
  partial `sys.modules.pop` that could duplicate `@register` decorators) and prewarms a fresh
  `SubInterpreterPlanPool` on a background thread. Incoming runs always join that thread before
  checking thread count or calling `os.fork()`.

Three edge cases remain inherent to incremental selection and shared OS processes, each guarded by
explicit defenses:

1. **Dynamic imports and external data files under `--affected` and `watch`**: Static `import`
   graphs cannot observe `importlib.import_module(dynamic_name)` or changes to non-Python fixture
   data (such as `.json` or `.yaml` schemas). `ryjin` unions the static `heki_semantic`
   reverse-import closure with persisted dynamic reachability edges (`.ryjin_cache/dyn_reach_v1.json`)
   and falls back to the full test suite on unindexed files or parse errors. For CI merge gates, run
   the full suite (`ryjin --cold -n auto --cov`) instead of `--affected`.
2. **Tests that inspect docstrings, annotations, or line numbers under semantic early cutoff**:
   Grammar-in-docstring parsers (such as PLY), runtime annotations (Pydantic, `@dataclass`,
   FastAPI), and linter tests asserting line numbers via `inspect.getsourcelines()`,
   `inspect.getsource()`, `linecache`, `f_lineno`, or `co_firstlineno` can change behavior on
   comments or whitespace edits. `ryjin` preserves all class-field and function-signature
   annotations, disables docstring normalization when `doctest` is active or `__doc__` / `doctest`
   is referenced, and falls back to raw source-byte hashing when source or line-number
   introspection APIs appear in a file.
3. **OS-process-global mutations inside C extensions (`chdir`, environment variables, C `static`
   state)**: `PEP 734` sub-interpreters isolate Python heaps but share the OS process (`PID`,
   working directory, and environment variables). Python-level mutations (`os.chdir`, `os.umask`,
   `monkeypatch.setenv`, `pytester`) are statically routed to `fork`, and single-phase C extensions
   fall back automatically to `fork` on `ImportError`. When a multi-phase C extension mutates
   OS-process state internally in C, pass `--backend fork` to enforce full OS-process isolation.

## Soundness invariants

Each optimization activates only when its runtime or static safety condition holds:

| Optimization | Guarantee |
| --- | --- |
| Direct call fast path | When no non-builtin hook is registered and all parameters (including pure `scope="function"` fixtures and `tmp_path`) resolve to direct identity projections, the fast path matches the standard pytest protocol identically |
| Lazy Cartesian parameter slicing | Outer-axis chunked lazy expansion equals eager Cartesian expansion |
| 3-valued static `-k`/`-m` filter | A static false evaluation implies runtime false, guaranteeing zero missed tests |
| Zero-`assert` AST bypass | Assertion rewriting is the exact identity function on modules without `assert` |
| Chunked work queue & fixture-scope grouping | Partitions flatten exactly with zero dropped or duplicated items, and grouped scopes never collide across workers |
| Semantic early cutoff | Equal semantic AST hashes preserve class-field and signature annotations, guarded docstrings, and source-line introspection APIs |

## Continuous verification and distribution

- `./action.yml` installs prebuilt `ryjin` wheels from GitHub Releases or PyPI with `sha256`
  verification (falling back to `uv`/`pip`), caches `.ryjin_cache`, and executes configured
  arguments cleanly across Linux, macOS, and Windows.
- `.github/workflows/conformance.yml` runs `scripts/diff_oracle.py` (`DIFFS = 0` gate) weekly
  against pinned commits of `iniconfig`, `tomli`, `pluggy`, `packaging`, `click`, `dirty-equals`,
  and `httpx`.

## Verification commands

```bash
cargo metadata --locked --format-version 1 > /dev/null
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
python3 scripts/release_check.py metadata
python3 scripts/build_docs.py --check
python3 scripts/build_llms_txt.py --check
uv run --only-group heki heki check .
python3 scripts/diff_oracle.py --ryjin target/release/ryjin --repo /path/to/target_repo
```

## Name

*ryjin* blends *Raijin* (雷神, the Japanese god of thunder and lightning, pictured with a ring of
thunder drums) with **R**ust and P**y**thon (*ry*).
