# `ryjin` Architecture Map

`ryjin` (`R`ust + P`y`thon + Rai`jin`) is a fast drop-in `pytest` and `unittest`
execution engine written in Rust and Python. It ships via `maturin` with `bindings = "bin"` and
`python-source = "python"`, combining the native `ryjin` CLI binary and the zero-dependency
`ryjin.pydantic_ai` companion package in a single wheel.

## 1. Crate & Directory Layout

- `crates/ryjin/src/`:
  - `lib.rs`: Library exports for unit and integration testing.
  - `main.rs`: Top-level CLI entrypoint wiring all subcommands (`run`, `collect`, `affected`,
    `daemon`, `doctor`, `plan`, `watch`, `dev`, `attach`) and drop-in pytest argv routing.
  - `cli.rs`: Omitted-`run` argv normalization, pytest-compatible flag parser (`-x`/`--maxfail`,
    `--lf`/`--ff`/`--lfnf`/`--cache-clear`), `-n auto` resolution, `--shard` / `--splits`+`--group`
    parsing, and passthrough detection for `--pdb`, `-s`, IDE runners (`vscode_pytest`,
    `_jb_pytest_runner.py`), and unknown third-party flags.
  - `cli_flags.rs`: Extended pytest CLI flag parsers (`--cov-*`, `--disable-warnings`,
    `--import-mode`, `--ignore-glob`, `--deselect`, `--basetemp`, `-c`/`--config-file`, `--dist`,
    `-p`) and passthrough plugin classification.
  - `lastfailed.rs`: `.pytest_cache/v/cache/lastfailed` interoperability for `--lf`, `--ff`,
    `--lfnf`, and `--cache-clear`.
  - `prefetch.rs`: Cold `.pyc` page-cache prefetching ahead of worker imports.
  - `pure_opt.rs`: Rust implementation (`heki_ast` + `rayon` + `blake3`) of 3-valued static
    `-k`/`-m` pruning, zero-`assert` AST checks, OS-global mutation routing, stateful order lock
    detection, chunked queue sizing, and semantic AST early cutoff.
  - `collector.rs`: Zero-import parallel static AST test, fixture, and Cartesian `parametrize`
    collector built on `heki_ast`.
  - `affected.rs`: Transitive reverse-import closure built on `heki_semantic` and `heki_env`
    covering src-layout, flat-layout, and root `conftest.py` files, unioned with persisted
    subprocess dynamic reachability edges (`.ryjin_cache/dyn_reach_v1.json`).
  - `coverage.rs`: Parallel `heki_ast` + `rayon` executable-line coverage analyzer, report
    renderers (`term`, `term-missing`, `xml`, `lcov`, `json`), `--cov-fail-under` gate, and dynamic
    reachability persistence.
  - `daemon.rs`: Cross-OS warm daemon supervisor and RPC client supporting Unix Domain Sockets
    (Linux / macOS) and authenticated loopback TCP (`127.0.0.1` with random token, Windows and
    `RYJIN_DAEMON_TRANSPORT=tcp`), hard wall-clock `--timeout` enforcement, cold runner execution,
    and single-process `_pytest` passthrough.
  - `doctor.rs`: `ryjin doctor` static repository diagnostics and `ryjin plan` execution backend
    and duration-weighted shard visualizer.
  - `watch.rs`: `notify`-driven file watcher with debounced semantic early cutoff, `--affected`
    re-execution, and `--dap` / `--break-on-fail` coordination.
  - `dev.rs`: `ryjin dev --cmd` application supervisor with concurrent background affected testing
    and `ryjin attach <pid> --probe` (`PEP 768` `sys.remote_exec` on Python 3.14+ with
    authenticated `ryjin dev` fallback when OS policy denies `task_for_pid`).
  - `zygote_host.py`: Embedded Python execution host:
    - **Sub-interpreter backend (`PEP 734` `concurrent.interpreters`)**: Auto-selected on Python
      3.14+ with isolated-heap sub-interpreters (`allow_daemon_threads=True`), serialized startup
      imports, and disjoint `sys.monitoring` tool slots (`DEBUGGER_ID = 0`, `PROBE_TOOL_ID = 3`,
      `COVERAGE_TOOL_ID = 4`).
    - **Fork backend (`fork` / in-process serial fallback)**: Full C-extension and OS-global
      mutation compatibility across CPython 3.11-3.15 with fixture-scope grouping, session-fixture
      lookahead preservation, subprocess `.marshal` coverage spooling, built-in zero-overhead
      `benchmark` passthrough fixture, `--llm` first-party frame elision and secret redaction,
      `--locals` traceback capture, `--probe` local monitoring, and an embedded DAP server.
- `python/ryjin/`:
  - `__init__.py`: Package version and `find_ryjin_binary()` locator.
  - `pydantic_ai.py`: Optional-dependency Pydantic AI V2 `RyjinCapability` providing
    `ryjin_test`, `ryjin_probe`, post-edit `after_tool_execute` hook, and no-`print` debugging
    instructions.
- `heki_ast`, `heki_env` (`default-features = false`), `heki_semantic`: External static analysis
  crates consumed from `https://github.com/koxudaxi/heki` at tag `v0.40.0`. Never link
  `heki_effect`.
- `scripts/`:
  - `diff_oracle.py`: Differential parity gate verifying `DIFFS = 0` against upstream `pytest`.
  - `build_docs.py` & `build_llms_txt.py`: Documentation consistency checks and `llms.txt`
    generators.
  - `set_release_versions.py` & `release_check.py`: Release manifest stamper and wheel/sdist/
    metadata verifier.
  - `release_draft_common.py`, `resolve_release_draft_pr.py`, `prepare_release_draft_artifacts.py`,
    `prepare_release_draft_analysis.py`, `validate_release_draft_analysis.py`,
    `update_release_draft.py`, `report_release_analysis_failure.py`: Automated release draft
    breaking-change analysis helpers.
- `docs/` & `zensical.toml`: Product documentation site, theme overrides, and visual assets.
- `action.yml`: Official composite GitHub Action installing prebuilt `ryjin` wheels (with
  `sha256` verification and `uv`/`pip` fallback), caching `.ryjin_cache`, and executing configured
  CLI arguments.
- `.github/workflows/`: CI (`ci.yml`), weekly ecosystem conformance (`conformance.yml`),
  documentation deploy/preview, release publishing (including GitHub Release asset uploads),
  release sync, and draft release analysis workflows.
