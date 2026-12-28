# Rules for working on ryjin

`ryjin` is a Rust + Python drop-in `pytest` and `unittest` execution engine,
shipped as a single wheel via `maturin` (`bindings = "bin"` and `python-source = "python"`). Every
change in this repository keeps the rules and invariants below.

## 1. Where to read
- Read [ARCHITECTURE.md](ARCHITECTURE.md) for the crate, Python package, and host map.

## 2. Hard architecture & runtime invariants
1. **Rust safety & dependency boundaries**:
   - `unsafe_code = "forbid"` across the entire Cargo workspace.
   - `crates/ryjin` never depends on `heki_effect`.
   - Only `heki_ast` depends on `ruff_python_parser`, `ruff_python_ast`, or
     `ruff_text_size`.
   - Consume `heki_ast`, `heki_env` (`default-features = false`), and `heki_semantic` directly
     from `https://github.com/koxudaxi/heki` at tag `v0.43.0` (never vendor `crates/heki_*`), and
     keep root `Cargo.toml`, `crates/ryjin`, `pyproject.toml`, and `python/ryjin/__init__.py` on
     the `ryjin` release version (`0.3.0`).
   - Keep new `.rs` source files under `crates/ryjin/src/` modular and at or below 1,200 lines.
2. **Preserve `.venv/bin/python` symlinks**:
   - Never call `Path::canonicalize()` on a Python interpreter path in `daemon.rs`, `dev.rs`, or
     `main.rs`; always use `std::path::absolute`. Dereferencing `.venv/bin/python` causes CPython
     to miss `pyvenv.cfg` and lose the virtual environment's `site-packages`.
3. **One collection per `pytest.Session`**:
   - Never call `perform_collect()` or `pytest_collection` twice on the same `Config` or `Session`.
4. **Direct call fast path observational equivalence**:
   - The direct call fast path and lazy Cartesian parameter grouping may activate only when
     post-collection hook inspection confirms no non-builtin hook (including
     `pytest_runtest_logreport` and other report hooks) is registered and all item parameters
     resolve to direct identity projections.
5. **Freshness & semantic AST early cutoff soundness**:
   - Never erase class-body field annotations (Pydantic / `@dataclass`) or function signature
     annotations (FastAPI / `inspect.signature`).
   - Only erase dead `if TYPE_CHECKING:` blocks after proving `TYPE_CHECKING` (or the `typing`
     module alias) is imported at top level and never rebound or mutated anywhere in the module.
   - Only erase docstrings when `doctest` is inactive and `__doc__` / `doctest` is unreferenced.
   - Warm daemons stat-check all tracked first-party `.py` files (including root `conftest.py` and
     flat-layout modules) and pytest config files before every run and evict dirty modules and
     cached plans immediately.
6. **Python 3.14+ `PEP 734` sub-interpreter contract**:
   - Always pass `-p no:faulthandler` inside sub-interpreters.
   - Guard `gc.freeze = lambda: None` inside sub-interpreters, serialize initial sub-interpreter
     imports (`i0` before `i1..i_{W-1}`), forward CLI filters (`ignores`, `override_ini`,
     `warnings`) to every worker, and run custom `pytest_sessionfinish` hooks sequentially after
     worker threads join.
   - Create sub-interpreters with `_interpreters.new_config("isolated", allow_daemon_threads=True)`,
     fall back cleanly to the fork backend (`fork` / in-process serial) on single-phase
     C-extension `ImportError`, and statically route suites with OS-process-global mutations
     (`os.umask`, `os.chdir`, `monkeypatch.setenv`, `pytester`) directly to the fork backend via
     `heki_ast`.
7. **Fork, fixture-scope grouping, and `sys.monitoring` slot isolation**:
   - Guard `_tmp_path_factory` with `hasattr`; reset `asyncio.set_event_loop(None)` inside
     `catch_warnings`; never call `os.fork()` when active threads > 1; skip `gc.freeze()` when
     Hypothesis tests exist; distribute non-autouse `scope="session"` fixtures across parallel
     workers like `pytest-xdist` (pinning only fixed-port server session fixtures to Worker 0);
     preserve session fixtures across work-unit boundaries using lookahead `nextitem` /
     `teardown_exact(sess)`; scrub `PYTEST_XDIST_WORKER` on `pytester` items; open `flock` FDs
     after `os.fork()`; check every forked child exit status and require a valid result file; do
     not inflate top-level `passed` counts with `pytest 9.2+` `SubtestReport`; auto-load
     `[project.entry-points.pytest11]`; absorb consolidated plugin flags and `strict = true`
     markers in `_RyjinBuiltinFlagsPlugin`; and only split dominant classes/modules across workers
     when free of class/module-scoped fixtures and lifecycle hooks.
   - Keep `sys.monitoring` tool slots strictly disjoint: `DEBUGGER_ID = 0` for `--dap`,
     `PROBE_TOOL_ID = 3` for `--probe` and `ryjin attach`, and `COVERAGE_TOOL_ID = 1` for `--cov`.
     For `--probe` and `--dap`, register `set_local_events` only on target `CodeType` objects and
     return `sys.monitoring.DISABLE` once inactive so non-target code executes at native speed.
8. **Language, naming, and comments**:
   - English only in code, comments, documentation, tests, commit messages, and pull requests.
   - Express behavior through clear names. Add comments only to explain *why* a non-obvious
     runtime constraint exists; avoid banner dividers, numbered invariant labels, internal
     codenames, development history, or roadmaps.

## 3. Mandatory verification commands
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
