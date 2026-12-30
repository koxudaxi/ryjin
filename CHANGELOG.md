# Changelog

All notable changes to ryjin are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.5.13] - 2026-12-30

### Changed

- Broadened POSIX per-file fork isolation during `--replay-cache` recording to cover suites with
  `pytest_sessionfinish`, `pytest_unconfigure`, synchronous `scope="session"` fixtures (pre-warmed
  once in the worker parent with their dependency slices absorbed into each forked capsule), and
  third-party plugin `request` usage (such as `pytest-mock` and `pytest-asyncio`), and reported
  non-fork reasons via stderr and `--llm`.
- Kept test files whole (or capped splits at active worker count) during `--replay-cache` recording
  even when `durations_v1.json` is populated, eliminating hundreds of single-item fork spawns.
- Narrowed AST introspection flags by registering imported names as aliases instead of emitting
  module-level bits on imports, restricting `Expr::Name` lookups to dunder metadata, handling
  `f_code.<safe_attr>` contextually, removing bare `positions` / `starts_line` / `lineno` /
  `_getframe` / `currentframe` / blanket `dis` triggers, and classifying `object.__getattr__`
  `"__code__"` readers into signature-only (`sig:`) vs full (`code:`) checks via stack-machine
  inspection while bumping `STORE_VERSION` to `11`.
- Recorded collection-time shared-module function calls into `module_import_symbols` so values
  materialized during collection of another file (`parametrize`, `lru_cache`, `cached_property`,
  module globals, `skipif`, `pytest_generate_tests`) invalidate dependent capsules soundly.

### Fixed

- Excluded `.venv` and `site-packages` files in `on_code_attr_read` via `_classify_owner_file` so
  in-project virtual environments no longer trigger `missing fingerprint` misses on
  `inspect.signature()`.
- Retained strong references to observed `CodeType` objects in `_seen_codes` so garbage-collected
  dynamic modules cannot reuse `id(code)` and bypass recording.
- Installed and restored runtime line-number observers on `warnings.WarningMessage.lineno`,
  `logging.LogRecord.lineno`, `logging.Formatter.format`, `warnings.formatwarning`, and
  `LogCaptureFixture.text`, and walked caller frames for `f_lineno` readers (including `%(lineno)d`
  loaded from external data files).
- Recovered cleanly from `os._exit()` / crashes inside forked replay grandchildren by flushing the
  active node's failure record and continuing remaining items in a fresh child without caching the
  crashed file.

## [0.5.12] - 2026-12-30

### Changed

- Isolated POSIX `--replay-cache` recording into a fresh copy-on-write fork per test-file group
  inside worker processes, running one-shot `PY_START` observation without per-call frame walking
  or `lru_cache` / descriptor / fixture `mon.restart_events()` overhead on isolated whole-file
  capsules.
- Split `CODE_POSITIONS` (`co_positions`, `co_lines`, `co_linetable`, `co_lnotab`) from
  `CODE_INTERNALS` (`__code__`, `co_names`, `co_freevars`, `co_consts`, `co_varnames`,
  `co_cellvars`, `co_code`, `dis`), recorded inspected targets via CPython's `object.__getattr__`
  audit event for `"__code__"`, and bumped `STORE_VERSION` to `10`.
- Narrowed `LINE_NUMBERS` introspection by removing bare `lineno`, `sys._getframe`, and
  `inspect.currentframe` triggers while keeping `co_firstlineno`, `f_lineno`, `tb_lineno`,
  traceback/stack helpers, warning-capture `.lineno`, and `caplog.text` / `caplog.lineno` checks.

### Fixed

- Restored `inspect.getdoc` and `inspect.cleandoc` tracking in `DOC_OR_ATTR_META` so docstring
  edits on uncalled methods invalidate replay capsules soundly while comment edits still replay.
- Detected `caplog.text` / `caplog.lineno` line-number dependencies when a test receives `caplog`.
- Eliminated cross-file shared-state leakage during POSIX `--replay-cache` recording (including
  lazy module caches, custom cache objects, `__getattr__`, `dict.__missing__`, `defaultdict`,
  shared object mutations, `ThreadPoolExecutor` dict caches, `linecache`, and lazy data-file
  loads) and extended the non-fork fallback to attach I/O to `LOAD_GLOBAL` callers.

## [0.5.11] - 2026-12-29

### Changed

- Separated replay introspection tracking into symbol-scoped, orthogonal categories (`RAW_SOURCE`,
  `DOC_OR_ATTR_META`, `CODE_INTERNALS`, `LINE_NUMBERS`) in `replay_introspect.rs`, keeping `exec` /
  `eval` from escalating unrelated modules and avoiding full-suite invalidation on unused helpers
  referencing `__doc__`, `f_lineno`, or `co_positions`.
- Added deterministic AST anchors (`top_anchors` and `inner_anchors`) for `build_line_remap` so
  `--cov --cov-branch` comment-line shifts inside classes with docstrings, multi-line constants,
  multi-line lambdas, and `if TYPE_CHECKING:` blocks replay cleanly with exact coverage parity.
- Trusted exact runtime environment observations (`runtime_env_keys`, `runtime_env_all`,
  `env_deps`) whenever `has_recorded_env` / `has_scope_env` is true (also wrapping
  `os._Environ.__repr__`), eliminating false `EnvAccess::All` invalidations on `os.environ.get(KEY)`
  and `os.environ.setdefault(...)`.
- Kept `PY_START` active on workspace modules during replay recording instead of issuing global
  `sys.monitoring.restart_events()` on every `lru_cache` / `cached_property` miss.
- Propagated runtime dependencies across stateful closures, receiver methods, module-global
  caches, multi-hop callees, and custom workspace non-data descriptors.

### Fixed

- Recorded `mtime_ns = 0` for `stat:dir` entries so `__pycache__` creation inside inspected
  directories during a fresh checkout does not invalidate the first replay record.
- Replaced hardcoded `tests/data` skips in `on_stat` and `CollectionReplayTracker.on_open` with
  imported-module detection so `exists()` and `stat().st_size` probes on non-imported `.py` files
  outside `tests/data` invalidate soundly.
- Checked `old_m.top_level_fp != new_m.top_level_fp` during branch-arc remapping and required
  `attr_meta_fp` equality in `conftest_semantically_equal`.

## [0.5.10] - 2026-12-29

### Changed

- Cached per-file and per-frame path classification inside `--replay-cache` (`_find_owner`,
  `_is_internal_runner_call`, `_match_workspace_rel`) and short-circuited empty/repeated
  `@lru_cache` dependency slices so import-time cached calls no longer trigger redundant
  `realpath`/`lstat` storms.
- Decoupled ordinary variable-name `getattr(obj, name)` / `hasattr(obj, name)` from
  `INTROSPECTS_SOURCE_OR_DOC` and decoupled `EnvAccess::All` from introspection flags (relying
  on runtime `os._Environ` read tracking), eliminating whole-suite invalidations on unrelated
  edits and environment variables.
- Propagated replay dependencies across shared pytest fixtures (`scope != "function"`),
  `functools.cached_property` on shared objects, lazy first-time module imports
  (`module_import_symbols`), and `MUTATES_SHARED_STATE` dict/global cache helpers (callees and
  observed worker symbol I/O).
- Scoped cross-module `unsafe_ast_shift` invalidation to capsules touching any introspecting
  module so `co_firstlineno` and `__doc__` assertions invalidate across module boundaries.

### Fixed

- Treated `multiprocessing` / process-spawn audit events (`_posixsubprocess.fork_exec`,
  `os.fork`, `os.posix_spawn*`, `os.spawn`, `winapi.CreateProcess`) as non-hermetic outside
  allowlisted pure binaries.
- Tracked missing module probes via `importlib.machinery.PathFinder.find_spec` and invalidated
  capsules when `direct_imports` changes.
- Tracked `sqlite3.connect` database files (and `-wal` / `-shm` sidecars), symlink target
  chains (`symlink:`), and `os.access` permission mode bits (`mode`).
- Installed `threading.settrace` inside `_SettraceHub` so Python 3.11 `sys.settrace` replay
  tracking observes functions executed in worker threads.

## [0.5.9] - 2026-12-29

### Added

- Added partial hermetic slice replay inside test files containing `subprocess` / `os.system`
  items, plus stderr and `--llm` (`replay_unreplayed`) diagnostics reporting non-replayable
  and partially live files with their concrete cause.

### Changed

- Tracked directory listings (`glob` / `rglob` / `iterdir` / `scandir` / `listdir`),
  existence/stat probes (`exists` / `is_file` / `stat` / `lstat`), collection/import-time data
  and directory reads across all backends, and first-party `@functools.lru_cache` /
  `@functools.cache` hit dependencies under `--replay-cache`.
- Scoped `--replay-cache` module, class-body, `@property` accessor, collection-symbol, and
  environment-variable invalidation to symbol and import-closure granularity so unrelated
  environment variables and method-body edits in class-bearing modules preserve unaffected
  capsules.

### Fixed

- Extended fresh 64 KiB interpreter frame-stack chunk alignment
  (`_get_py311_fresh_chunk_caller`) to Python 3.12 (`(3, 11)` and `(3, 12)`) so deep recursive
  call stacks on Python 3.12 no longer thrash 16 KiB `_PyStackChunk` boundaries.
- Preserved `pytest` exit code `4` under `--replay-cache` when any explicit CLI target path
  does not exist.

## [0.5.8] - 2026-12-29

### Changed

- Split order-locked test files across workers on explicit `-n <N>` even when `--dist` is
  omitted (matching `pytest-xdist` default `load` behavior), while keeping bare `ryjin`
  fail-closed and keeping `@pytest.mark.xdist_group` pinned without `--dist`.
- Printed a one-line `ryjin: note: running with workers=1 (<reason>)` message on stderr
  when a parallel run is capped to a single worker.

### Fixed

- Aligned Python 3.11 worker execution onto a fresh 64 KiB interpreter frame-stack chunk so
  deep CPU-bound call stacks no longer thrash `tstate->datastack_chunk` boundaries in
  forked workers.

## [0.5.7] - 2026-12-28

### Added

- Added `--io-workers <N|auto|off>`, `--no-io-workers`, and `RYJIN_NO_IO_WORKERS=1` to
  control or disable auxiliary blocking-I/O workers explicitly.

### Changed

- Excluded CPU-bound `subprocess` and `asyncio.create_subprocess_*` tests from auxiliary
  blocking-I/O worker selection, capped default auxiliary workers to spare CPU cores
  (`max(0, available_cpus - workers)`), and skipped blocking-I/O pre-scanning when
  auxiliary workers cannot spawn so 4-core `-n auto` CI runners never oversubscribe CPU
  or memory.
- Defaulted single explicit `file.py::node` targets (when `-n` is omitted) and mutating
  `--inline-snapshot=create|fix|update` runs to single-worker serial execution (`workers=1`)
  matching `pytest`.

### Fixed

- Set and restored `PYTEST_XDIST_WORKER_COUNT` and `PYTEST_XDIST_TESTRUNUID` during
  collection across all backends while preserving controller identity (`PYTEST_XDIST_WORKER`
  unset) during shared pre-fork collection, and bounded auxiliary blocking-I/O worker IDs
  within `gw1..gw{N-1}` with a per-slot `flock` barrier preventing `pytest_sessionfinish`
  overlap.
- Propagated `PYTEST_XDIST_*` and `workerinput` static exclusions across `conftest.py`
  imports, multi-hop first-party helper modules, module-level bindings, function-local
  imports, and `getfixturevalue` at symbol granularity.
- Stripped internal `zygote_host.py` frames from non-`--llm` failure tracebacks and
  wrote empty JUnit XML and CTRF reports when post-configure collection raises
  `pytest.UsageError` (such as nonexistent test node targets).

## [0.5.6] - 2026-12-28

### Added

- Added static AST blocking-I/O detection (`io_lanes_blocking.rs`) and an auxiliary
  two-queue work-stealing lane in forked multi-worker runs so blocking network, local HTTP
  server, database, and subprocess tests overlap with CPU-bound tests while preserving
  `PYTEST_XDIST_WORKER_COUNT`.

### Changed

- Isolated per-worker `_tmp_path_factory._exit_stack` on fork and moved deferred
  `basetemp` cleanup and builtin `pytest_unconfigure` execution outside `finish_lock` so
  multi-worker teardown runs in parallel.
- Precomputed `JUMP_FORWARD` / `JUMP_BACKWARD` bytecode strides in `_resolve_branch_arc`,
  cached AST multiline maps across items (`_GLOBAL_ML_CACHE`), and batched SQLite `file`
  and `arc` inserts in `cov_datafile.rs`.
- Bypassed collection file-open wrapping in cold CLI runs, froze pre-fork GC generations
  when Hypothesis is absent, and parallelized target-scoped import-closure BFS with Rayon.

### Fixed

- Drained `_pytest.unraisableexception` and `_pytest.threadexception` queues across
  sync/async direct-call items, batched async items, and symbolic parametrized groups
  (including setup and exception paths) so background thread and `__del__` exceptions fail
  matching `pytest`.

## [0.5.5] - 2026-12-28

### Added

- Made `--replay-cache` (`STORE_VERSION = 3`) CI-portable with relative-path scope keys,
  portable runtime identity, `PATH`-based pure-binary validation, volatile runner
  environment filtering, `dir_fd` path resolution for `shutil.rmtree` / `tmp_path`,
  `pyvenv.cfg`-based virtualenv exclusion, compiled template and `tests/data` tracking,
  symbol-scoped nondeterminism with unconditional autouse time-freeze support (denying
  returned/branched/mutated helper timers and RNG calls), and exact collection-time
  `import_cov` / `import_branches` replay parity.
- Added genuine `-s` (`no_user_site`) and `-P` (`safe_path`) fork-server layers (`_s`, `_p`,
  `_b` suffixes) and in-process nested fork-server propagation for non-isolated grandchild
  launches in `_subproc_zygote.py`.

### Changed

- Removed the 256-case cap on `SymbolicParamAxisGroup` slicing so large single-function
  parametrized suites distribute across all `-n` workers.
- Deduplicated Rust preflight file scans (`runner.rs`, `prefetch.rs`,
  `prefetch_scoping.rs`), stopped parallel work-unit pre-claiming while preserving shared
  non-session fixture scopes, and cached path normalization and `.next_u` unlinks in hot
  execution loops.

### Fixed

- Fixed the Python 3.15 startup `KeyError` crash where `opcode._inline_cache_entries`
  changed from `dict` to `frozendict` by checking `collections.abc.Mapping`.
- Fixed the Python 3.12/3.13 `__spec__.loader` deprecation warning during caller-frame
  `warnings.warn_explicit` calls by defining `__spec__` on `zygote_host.py`.
- Isolated worker `__main__` modules so `multiprocessing.get_context("spawn")` children do
  not re-import `zygote_host.py` as `__mp_main__`.
- Preserved `xdist_group` worker affinity when combined with custom non-autouse
  `scope="session"` fixtures under `--dist=worksteal` / `--dist=load`.
- Fixed the duplicate `"subproc_cov"` request key overwriting subprocess coverage under
  `-E`/`-I`/probes by renaming the propagated flag to `"nested_subproc_cov"`.

## [0.5.4] - 2026-12-28

### Added

- Detected external non-Python CLI subprocesses (`git`, `uv`, `tar`, `shell=True`,
  `create_subprocess_*`) for `-n auto` I/O-lane worker scaling and exported `subproc_files`
  from `pure_opt.rs` to `runner.rs`.

### Changed

- Expanded the direct-call fast path to support `wrapper=True` hooks,
  `pytest_runtest_logreport` parity (preserving captured `stdout`/`stderr` sections and
  `user_properties`), built-in `tmp_path_factory` / `pytestconfig`, AST-verified read-only
  `request` usage, and Hypothesis coexistence.
- Optimized post-collection planning (`path_rel_cache`, single-pass `xdist_group` grouping,
  Rust-supplied `subproc_files`, coalesced small fast buckets) and branch coverage tracing
  with a compact `co.co_code` non-jump fallthrough step table.
- Accelerated child subprocess branch coverage with a `co.co_code` step table (avoiding
  per-function `dis.get_instructions`) and skipped redundant pre-`os._exit`
  `set_local_events(..., 0)` teardown loops in `flush_cov(True)`.
- Accelerated the `ryjin.snapshot` hot path.

### Fixed

- Fixed the `0.5.2+` Python 3.11 CTracer regression where `[tool.coverage.paths]` entries
  referencing `site-packages`/`dist-packages` enumerated thousands of unrelated files inside
  every forked child via `Coverage._post_save_work()`, by narrowing aliases to active
  `sys.path` package directories present in the canonical source tree, scoping subprocess
  `source=` to `cov_rel_prefixes`, and flushing `collector.flush_data()` directly.
- Fixed `# pragma: no branch` summary/JSON counting to match `coverage.py` (without letting a
  `match`-header pragma excuse uncovered `case` decisions).
- Fixed fork-server filtering in `_subproc_zygote.py` by replacing the raw docstring-matching
  `sys.modules` substring check with AST inspection (including constant `exec`/`eval`
  strings), restricting `hash` checks to `Load`-only references, and supporting UTF-8 /
  PEP 538 compatible locale environments.
- Fixed direct-call class tests to invoke `it.obj` directly so `request.function.__self__`
  and `self` share the same instance (refreshed on reruns), synchronized `item.funcargs`
  before wrapper access, and rejected mutating calls through `request`-rooted attributes
  (such as `request.node.addfinalizer`).

## [0.5.3] - 2026-12-28

### Fixed

- Preserved dot-prefixed `.tox/...` paths in `_normalize_rel_posix` instead of stripping the
  leading dot with `.lstrip("./")`, fixing missing wheel coverage when `[tool.coverage.paths]`
  is absent.
- Returned root-relative paths from `_cov_target_rel_key` for in-root files when no
  `[tool.coverage.paths]` remap group matches.
- Resolved existing and absolute filesystem `--cov` targets (such as
  `--cov <root>/.tox/.../site-packages/<pkg>`) in `_collect_cov_resolved_sources` so
  `resolved_source_overrides` remaps them to canonical source paths.
- Guarded `coverage.Coverage(...)`, `start()`, `stop()`, and `get_data()` with
  `warnings.catch_warnings()` across all three Python 3.11 CTracer sites so
  `filterwarnings = ["error"]` never lets `CoverageWarning` abort coverage collection.

## [0.5.2] - 2026-12-28

### Added

- `python -m ryjin` module entrypoint and `ryjin.main()` forwarding `--python` and exit codes,
  plus resolved `python=<path>` in the run summary line.
- Per-source `CoverageWarning: No data was collected for source ... (no-data-collected)`
  diagnostics when multiple `--cov` targets are configured and any target has zero hits.
- `heki` static-check CI job (`uv run --only-group heki --isolated heki check`).

### Changed

- Skipped single-phase C-extension pre-scans on serial runs (`-n 1`, `-n 0`, and `-p no:xdist`
  with `effective_workers < 2`) and enabled `-p no:xdist` serial auto-scaling.
- Deferred `dis.get_instructions()` and replaced dense offset-to-line maps with `bisect_right`
  tables across subprocess branch coverage tracers to reduce short-lived child startup overhead.

### Fixed

- Fixed installed-wheel `--cov <pkg>` coverage collection across Python 3.11
  (`coverage.Coverage` `source`/`source_pkgs` with parent-directory conversion for file targets
  and anchored/unanchored `[tool.coverage.paths]` alias preservation) and Python 3.12+ (TOML
  declaration-order `[tool.coverage.paths]` evaluation skipping excluded `site-packages`
  remaps), plus `pytest_runtestloop` coverage capture.
- Fixed Python 3.15 `python script.py` child execution in `_subproc_zygote.py` using public
  `io.open_code`, `pkgutil.read_code`, and `compile(..., dont_inherit=True)`.
- Fixed missing child subprocess `stderr` in failed test reports across direct-call, protocol,
  and compact `--llm` paths with 1 MiB tail-preserving fd capture.
- Fixed `VIRTUAL_ENV` detection on symlinked checkouts, pytest-aware co-located `exe-venv`
  selection (preserving project `.venv` fallback for isolated tool installs and
  symlink-preserving `PATH` lookup for bare `argv[0]`), and `--require-tests` exit code `0`
  when custom `pytest_runtestloop` hooks handle the session.

## [0.5.1] - 2026-12-28

### Added

- `--no-src-path` flag (`RYJIN_NO_SRC_PATH=1`) to skip prepending `<root>/src` ahead of
  installed wheels, plus `stateful_order_locked_paths` visibility in `ryjin plan --json` and
  human plan previews.
- Self-gating `.pth` subprocess coverage hook (`zzz_ryjin_cov_<pid>_<uid>.pth`) with
  `SIGTERM`-safe atomic spool flushing, `os._exit` / `SIGTERM` / `os.register_at_fork` hooks,
  and Python 3.11 in-memory `coverage.Coverage` (`CTracer`) fast paths.
- Mid-test worker crash (`os._exit` / signal) nodeid attribution, partial JUnit case salvage,
  lookahead and unclaimed-queue preservation across repeated respawns, and single-threaded
  replacement worker recovery for `fork` and `spawn` backends.

### Changed

- Upgraded `heki_ast`, `heki_env` (`default-features = false`), and `heki_semantic` from
  `v0.42.0` to `v0.43.0`.
- Unlocked heuristic `stateful_order_locked_files` under `--dist=worksteal` and `--dist=load`
  (when unseeded, single-shard, and non-mutating) while preserving class/module/package fixtures
  and `xdist_group` affinity, and unlocked balanced `sys.modules` cleanup loops in the static
  hazard scanner.
- Enabled native branch coverage execution for `[tool.coverage.run] branch = true` without
  silent pytest passthrough, preferred active non-pre-commit `VIRTUAL_ENV` interpreters, and
  emitted explicit notes for remaining pytest passthrough and single-worker mutating
  `--inline-snapshot` runs.

### Fixed

- Fixed non-editable wheel vs. `<root>/src` `sys.path` precedence (ignoring data-only PEP 420
  namespace directories), installed-wheel and absolute-path `--cov` source scoping, and
  `CoverageWarning: No data was collected. (no-data-collected)` reporting.
- Fixed POSIX subprocess fork-server `__main__` / `__mp_main__` and
  `multiprocessing.process.ORIGINAL_DIR` synchronization, script/module `sys.modules` probe
  bypass, `watchfiles` prewarming denylist, and zero-allocation `poll()` when timeout is zero.
- Fixed subprocess branch coverage hot paths via `PY_START` + `set_local_events` and shared
  multiline header `.marshal` caching, registered `numprocesses` / `inline_snapshot` options
  and `PYTEST_XDIST_TESTRUNUID` on the builtin flags plugin, tightened macOS `/tmp` socket
  shortening cleanup, and used Windows-safe `OpenProcess` PID liveness checks in stale temp
  and `.pth` cleanup.

## [0.5.0] - 2026-12-27

### Added

- Native `coverage_conditional_plugin` rule evaluation
  (`[coverage:coverage_conditional_plugin.rules]`), direct Rust SQLite `.coverage` v7 data-file
  writing, and bare `--cov [SOURCE]` positional coverage-source parsing matching `pytest-cov`.
- File-slice shard hint support (`--test-part=path@k/n`) for large single-file suites and
  function/slice-granularity binary `--replay-cache` storage with `blake2b` hash fallback,
  read-only `os.open` tracking, semantic `conftest.py` fingerprinting, and a non-deterministic call
  deny-list.
- Active test nodeid timeout/hang diagnostics and automatic signal-handler cleanup for
  `ryjin_run_*` temporary directories.
- Four-suite automated pre-release benchmark runner (`scripts/update_benchmarks.py`) covering
  `pypa/packaging`, `pallets/click`, `fastapi/fastapi`, and `encode/django-rest-framework`
  alongside expanded parity verification across async I/O and enterprise database/ORM suites
  (`anyio`, `starlette`, `httpx`, `uvicorn`, `aiosqlite`, `tortoise-orm`, `alembic`, `sqlmodel`).

### Changed

- Upgraded `heki_ast`, `heki_env` (`default-features = false`), and `heki_semantic` from
  `v0.40.0` to `v0.42.0`, wiring `ModuleIdentity` semantic fingerprinting,
  `LoadKind::PathFromFile` and `LoadKind::PatchTarget` dependency hints, `PytestModule` 3-valued
  marker/keyword filtering (preserving external base-class mark inheritance), and target
  `PythonVersion` resolution.
- Upgraded `--affected` and `watch` selection to fail-closed precision: retained
  `if TYPE_CHECKING:` import edges unless statically proven prunable, added `pytest_plugins`,
  `mock.patch` / `monkeypatch.setattr`, and `__file__`-relative path edges, forwarded
  pure-barrel `__init__.py` symbols with side-effect guards, added four-channel `conftest.py`
  fixture-level invalidation, shared `dep_graph_v3.json` snapshots with `source_roots` validation,
  and hoisted `effective_test_files` config parsing out of per-file parallel loops.
- Replaced raw source-substring hazard checks across early cutoff, replay fingerprinting,
  collection, static pruning, and `ryjin doctor` with AST and
  `heki_semantic::ModuleHazardFlags` inspection, and scoped single-phase C-extension pre-checks
  and third-party prewarming to the target transitive import closure.
- Enabled worksteal splitting across workers for large single-file and dominant-module targets
  when free of class/module-scoped fixtures and lifecycle hooks, and removed
  `raise NotImplementedError` from implicit default coverage exclusions to match `coverage.py`
  defaults.

### Fixed

- Fixed child-process fidelity in the POSIX subprocess fork-server for `PYTHONUNBUFFERED`,
  inherited `umask`, `sys.orig_argv`, and per-child `PYTHONHASHSEED` randomization (including
  `-I`), while detecting function-local `import` module state mutations in async I/O lane
  classification.
- Fixed `match`/`case` branch coverage, diverging annotation-only `if`/`elif`/`else`/`match`
  branch decisions, PEP 649 deferred `__annotate__` coverage on Python 3.14+, scope-shadowed
  `@overload` / `@abstractmethod` stub retention, and multi-module file-reload alias coverage
  recording.
- Fixed custom `pytest_runtestloop` plugin fallback, `--pyargs` package/module target resolution,
  full-repo alphabetical directory collection order, fixed-port `uvicorn.config.Config`
  session-fixture pinning to Worker 0, and `pytest-django` database isolation routing.

## [0.4.0] - 2026-12-27

### Added

- Native `covdefaults` plugin support, `coverage.py` v7 SQLite `.coverage` data-file output
  (`COVERAGE_FILE` / `data_file` / `--cov-append`), and full branch/line parity across
  reloaded modules, duplicate code objects, loop exits, and chained exclusions.
- POSIX subprocess fork-server (`--no-subproc-zygote` opt-out) accelerating child Python CLI
  invocations across custom `PYTHONPATH` entries, `sitecustomize.py`, `-E`, `PYTHONHASHSEED=0`,
  `PYTHONWARNINGS`, and `PYTHONDONTWRITEBYTECODE`.
- Capsule-level hermetic test and branch-coverage replay cache (`--replay-cache`) with line and
  exit-arc bijection across comment and `if TYPE_CHECKING:` edits plus bytecode invalidation for
  changed first-party modules and `conftest.py` files.
- Static I/O lane scaling (`-n auto` memory-capped worker scaling for predominantly I/O-bound
  suites and shared-event-loop `asyncio.Semaphore(8)` batching with isolated `contextvars.Context`
  for hermetic async I/O tests) and pre-fork third-party C-extension prewarming on `--cold` runs.
- Expanded direct-call fast path supporting `monkeypatch`, sync and async `yield` function
  fixtures, `autouse=True` function fixtures, `@pytest.mark.usefixtures`, explicit
  `pytest-timeout` compatibility (refreshing custom timer hook detection after collection), and
  symbolic `@pytest.mark.parametrize` `ids=` (sequences and single-invocation callables) plus
  `pytest.param(..., id=...)`.

### Changed

- Consumed `heki_ast`, `heki_env` (`default-features = false`), and `heki_semantic` directly from
  the `heki` `v0.40.0` git tag in place of vendored crates, unifying pytest config, `[pytest11]`
  plugin, `[tool.uv.workspace]`, and C-extension resolution.
- Distributed non-autouse `scope="session"` fixtures across parallel workers (pinning only
  fixed-port server session fixtures to Worker 0) and improved cold duration-weighted LPT
  scheduling for `xdist_group` and subprocess-heavy suites.
- Claimed `sys.monitoring.COVERAGE_ID` (tool ID `1`) instead of tool ID `4` for `--cov`, disabled
  redundant in-process `PY_START` callbacks once bound, and saturated two-way legacy `BRANCH`
  callbacks with `sys.monitoring.DISABLE` on Python 3.12 and 3.13.

### Fixed

- Prevented warm daemon `KeyError` crashes after editing namespace packages (`__file__ is None`),
  stopped leaking `PYTEST_DISABLE_PLUGIN_AUTOLOAD=1` into child `pytest` processes, avoided
  redacting `PWD` paths as secrets, and added a zero-overhead JUnit XML fast path.
- Restored `-n 0` (`--workers=0`, `--numprocesses 0`) serial worker compatibility and unlinked
  ambiguous sub-second timestamp-based `.pyc` files on `--cold` runs and daemon spawns/restarts
  while preserving PEP 552 hash-based bytecode.

## [0.3.0] - 2026-12-26

### Added

- TDD Red-Green verification with `--expect-red` and enriched `--llm` failure events (`stage`,
  `exc_type`, `hit_project_code`) distinguishing `valid_red` (exit `0`, recorded in `lastfailed` for
  immediate `ryjin --lf`), `unexpected_green` (exit `1`), and `bad_red` (exit `1`), plus
  `expect_red` / `last_failed` support and Red-Green-Verify instructions in
  `ryjin.pydantic_ai.RyjinCapability`.
- Fail-fast execution with `-x` / `--exitfirst` and `--maxfail <N>` across serial and parallel
  runs (stopping workers promptly once the failure limit is reached).
- `pytest`-compatible `.pytest_cache` interop via `lastfailed.rs`: `--lf` / `--last-failed`,
  `--ff` / `--failed-first`, `--lfnf` / `--last-failed-no-failures <all|none>`, and `--cache-clear`
  sharing `.pytest_cache/v/cache/lastfailed` with upstream `pytest`.
- `@pytest.mark.xdist_group` worker-affinity grouping so cross-file tests sharing a group name
  execute sequentially on one worker without colliding.
- Cold `.pyc` page-cache prefetch (`prefetch.rs`) to warm bytecode files concurrently on cold runs
  before worker imports begin.
- Official composite GitHub Action (`./action.yml`) that installs prebuilt `ryjin` wheels from
  GitHub Releases or PyPI (with `sha256` verification and `uv`/`pip` fallback), caches
  `.ryjin_cache`, and runs configured arguments cleanly across Linux, macOS, and Windows.
- Weekly ecosystem conformance workflow (`.github/workflows/conformance.yml`) verifying `DIFFS = 0`
  parity via `scripts/diff_oracle.py` against pinned commits of `iniconfig`, `tomli`, `pluggy`,
  `packaging`, `click`, `dirty-equals`, and `httpx`.
- Fair 3-repository `-n auto --cov` Hero benchmark SVGs (`pypa/packaging`, `pallets/click`,
  `fastapi/fastapi`), `docs/comparison.md` runner comparison guide, copy-pasteable Red-Green agent
  snippet, and linked explanations for Pydantic AI and inline-snapshot.
- Async direct call fast path for function-scoped `asyncio` tests (`@pytest.mark.anyio` with
  `asyncio` backend and `@pytest.mark.asyncio` with function `loop_scope`), backed by a per-worker
  `asyncio.Runner` using fresh `contextvars.Context()` per test and cancelling/draining leaked
  tasks after each test (`trio`, async generators, custom `loop_scope`, and `unittest.TestCase`
  always stay on the standard pytest protocol).
- Pure non-generator `scope="session"` `autouse` fixture allowance on the direct call fast path
  (executed once per worker and cached on `FixtureDef.cached_result`).
- Clean background `SubInterpreterPlanPool` prewarming in the warm daemon on idle file edits
  (never performing partial `sys.modules.pop`, always joining the prewarm thread before `os.fork()`).
- Line-level diff coverage with `--diff-cov [REF]` and `--diff-cov-fail-under <PCT>` (terminal and
  compact `--llm` summary fields, exiting `1` when below threshold).
- Isolated `[tool.uv.workspace]` monorepo execution (`uv_workspace.rs`) with ancestor `.venv`
  resolution, member dependency propagation under `--affected`, and unified coverage, durations,
  JUnit XML, CTRF, and `--llm` aggregation.
- Phase duration reporting via `--durations <N>` and `--durations-min <SEC>` across `setup`,
  `call`, and `teardown`.

### Changed

- Updated vendored `heki_ast`, `heki_env`, and `heki_semantic` crates from `0.38.0` to `0.39.0`.
- Extended the direct call fast path to cover pure `scope="function"` fixtures and `tmp_path`
  when post-collection hook inspection confirms no blocking non-builtin hook is registered and all
  item parameters resolve to direct identity projections.
- Skipped loading `inline_snapshot.pytest_plugin` when no empty `snapshot()` call and no active
  `--inline-snapshot` reporting or mutating mode is configured so standalone `snapshot(x)` runs
  without per-test autouse hook overhead.
- Preferred project `./.venv` (and ancestor workspace `.venv`) over isolated `pre-commit` hook
  environments during interpreter resolution for `koxudaxi/ryjin-pre-commit` compatibility, and
  allowed flags between `--affected` and staged file paths.
- Scoped package/module/class `autouse` bucketing per item via `name2fixturedefs` and narrowed
  `stateful_order_locked` so read-only `os.environ` checks, `sys.modules`, and function-scoped
  `monkeypatch` fixtures no longer force large files into unsplit single-worker buckets.
- Set `OBJC_DISABLE_INITIALIZE_FORK_SAFETY=YES` at child interpreter launch on macOS when unset so
  `os.fork()` workers stay crash-free when libraries initialize CoreFoundation during collection.
- Updated `.github/workflows/release.yml` to upload all built wheel and sdist artifacts directly
  to the published GitHub Release (`github-release` job).
- Updated `.github/workflows/ci.yml` to lint `action.yml` alongside `.github/workflows` with
  `zizmor --offline`.

## [0.2.0] - 2026-12-25

### Added

- Live `pytest`-style streaming progress (`--progress`, `--no-progress`, `-q`) with ANSI in-place
  status ticks on TTYs and non-ANSI dot rows with percentages on CI logs across warm daemon and
  `--cold` runs (suppressed automatically under `--llm`).
- Default `-n auto` parallel workers out of the box, duration-weighted LPT fine-chunk scheduling
  (including stateless `anyio_backend` splitting so async tests scale across workers),
  target-scoped `sys.monitoring` local `LINE` coverage (`PY_START` gating), scoped `--cov=<src>`
  AST discovery, early `--ignore` directory pruning, instant `PEP 734` single-phase C-extension
  fallback with daemon-wide memoization, and unbounded non-control RPC reads.
- Parallel-safe supervisor-aggregated CI reports: `--junitxml` / `--junit-xml` (`xunit2` with
  `junit_suite_name`, `<failure>`, `<error>`, `<skipped>`, `<system-out>` rerun history,
  `<system-err>`, XML 1.0 control-char sanitization, and valid empty reports on early cutoff) and
  `--ctrf` (CTRF JSON with `results.tool`, `results.summary` including `flaky`, and
  `results.tests[]`).
- Built-in flaky test auto-retry replacing `pytest-rerunfailures`: `--reruns`, `--reruns-delay`,
  repeatable `--only-rerun <regex>`, and `@pytest.mark.flaky(reruns=..., reruns_delay=..., condition=...)`
  with full function-scoped fixture teardown/re-setup while preserving `scope="session"` fixtures,
  uninflated top-level counts, and compact `"reruns"` / `"flaky"` JSONL fields under `--llm`.
- Built-in `pytest-env` (`env`, `D:`/`R:` prefixes, `{VAR}` expansion) and `pytest-dotenv`
  (`env_files`, `env_override_existing_values`) applied in the parent coordinator before
  sub-interpreter creation, `fork`, or `spawn`, with baseline restoration and pool eviction on warm
  daemon edits plus conservative `--affected` fallback for `.env` / `.env.*` changes.
- Coexistence with `syrupy`: `--snapshot-update`, `--snapshot-warn-unused`, and
  `--snapshot-details` forward to `syrupy` alongside built-in `ryjin.snapshot`, grouping tests by
  parent directory with serialized write-backs during updates and capping workers to `1` for
  `--snapshot-warn-unused`.

### Changed

- Removed the legacy proof artifact file and the CI job for it so the repository uses pure `cargo`
  + `uv` tooling.
- Condensed `README.md` with FastAPI benchmark bar charts and absolute `raw.githubusercontent.com`
  asset URLs for PyPI rendering.

## [0.1.0] - 2026-12-25

### Added

- Initial release of ryjin, a Rust + Python drop-in `pytest` and `unittest` execution engine
  consolidating `pytest` with parallel execution (`-n`), coverage (`--cov`), affected-test selection
  (`--affected`), duration-weighted sharding (`--shard`, `--splits`/`--group`), hard timeouts
  (`--timeout`), deterministic shuffling (`--randomly-seed`), and `--llm` JSONL failure reporting
  in a single wheel with zero required Python dependencies.
- Parallel execution optimizations covering the direct call fast path, lazy Cartesian parameter
  slicing, the 3-valued static `-k`/`-m` filter, zero-`assert` AST bypass, fixture-scope grouping
  and chunked work queues, and semantic early cutoff while preserving class-field and signature
  annotations.
- Parallel worker host auto-selecting the fork-free sub-interpreter backend (`subinterp`,
  `PEP 734` `concurrent.interpreters`) on Python 3.14+, copy-on-write `fork` on POSIX Python
  3.11-3.13, and an isolated parallel `spawn` subprocess worker pool (`--backend spawn`) on
  Windows Python 3.11-3.13 or multi-threaded parents, with static routing for OS-process-global
  mutations and clean fallback for single-phase C-extensions.
- Git-aware `--affected` (`ryjin --affected` and `ryjin --affected <git_ref>`) with conservative
  full-suite fallback for pytest config files, root `conftest.py`, deleted Python files, and test
  fixture data edits, plus source-line introspection guards (`getsource`, `getsourcelines`,
  `linecache`, `f_lineno`, `co_firstlineno`).
- Dual snapshot testing support: built-in zero-dependency `from ryjin import snapshot` with
  parallel-safe `--snapshot-update` atomic reverse-offset patching via `heki_ast` (including
  loop/parametrize conflict rejection) and smart `inline-snapshot` integration (auto-disable when
  no empty `snapshot()` exists, file-affinity grouping with serialized `pytest_sessionfinish`
  write-backs for `create`/`fix`/`update`, and passthrough for `review`).
- Cross-platform persistent warm daemon (`ryjin daemon`) using Unix Domain Sockets on Linux and
  macOS and authenticated loopback TCP on Windows (`RYJIN_DAEMON_TRANSPORT=tcp`), with `.venv`
  symlink preservation and stat-based freshness eviction.
- Parallel `heki_ast` + `rayon` coverage reporting (`term`, `term-missing`, `xml`, `lcov`, `json`)
  and `--cov-fail-under` enforcement backed by `sys.monitoring` (`COVERAGE_TOOL_ID = 4`).
- Developer and coding-agent workflows: omitted-`run` drop-in CLI, `ryjin doctor`, `ryjin plan`,
  `--llm` / `--llm-full-tb` with first-party frame elision and secret redaction, `--locals`,
  one-shot `--probe` (`PROBE_TOOL_ID = 3`), `ryjin watch --dap --break-on-fail` (`DEBUGGER_ID = 0`),
  `ryjin dev --cmd`, and `ryjin attach <pid> --probe` (`PEP 768` `sys.remote_exec` with
  authenticated loopback fallback).
- Companion `ryjin.pydantic_ai.RyjinCapability` package bundled in the wheel for Pydantic AI V2
  without adding required runtime dependencies.

[0.5.13]: https://github.com/koxudaxi/ryjin/compare/v0.5.12...v0.5.13
[0.5.12]: https://github.com/koxudaxi/ryjin/compare/v0.5.11...v0.5.12
[0.5.11]: https://github.com/koxudaxi/ryjin/compare/v0.5.10...v0.5.11
[0.5.10]: https://github.com/koxudaxi/ryjin/compare/v0.5.9...v0.5.10
[0.5.9]: https://github.com/koxudaxi/ryjin/compare/v0.5.8...v0.5.9
[0.5.8]: https://github.com/koxudaxi/ryjin/compare/v0.5.7...v0.5.8
[0.5.7]: https://github.com/koxudaxi/ryjin/compare/v0.5.6...v0.5.7
[0.5.6]: https://github.com/koxudaxi/ryjin/compare/v0.5.5...v0.5.6
[0.5.5]: https://github.com/koxudaxi/ryjin/compare/v0.5.4...v0.5.5
[0.5.4]: https://github.com/koxudaxi/ryjin/compare/v0.5.3...v0.5.4
[0.5.3]: https://github.com/koxudaxi/ryjin/compare/v0.5.2...v0.5.3
[0.5.2]: https://github.com/koxudaxi/ryjin/compare/v0.5.1...v0.5.2
[0.5.1]: https://github.com/koxudaxi/ryjin/compare/v0.5.0...v0.5.1
[0.5.0]: https://github.com/koxudaxi/ryjin/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/koxudaxi/ryjin/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/koxudaxi/ryjin/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/koxudaxi/ryjin/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/koxudaxi/ryjin/releases/tag/v0.1.0
