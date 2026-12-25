# Changelog

All notable changes to ryjin are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.1.0] - Unreleased

### Added

- Initial release of ryjin, a formally verified Rust + Python drop-in `pytest` and `unittest`
  execution engine consolidating `pytest` with parallel execution (`-n`), coverage (`--cov`),
  affected-test selection (`--affected`), duration-weighted sharding (`--shard`,
  `--splits`/`--group`), hard timeouts (`--timeout`), deterministic shuffling (`--randomly-seed`),
  and `--llm` JSONL failure reporting in a single wheel with zero required Python dependencies.
- Machine-checked Lean 4.15.0 proofs (`specs/RyjinSpecs.lean`, `0` `sorry`) covering the direct
  call fast path, lazy Cartesian parameter slicing, the 3-valued static `-k`/`-m` filter,
  zero-`assert` AST bypass, fixture-scope grouping and chunked work queues, and semantic early
  cutoff while preserving class-field and signature annotations.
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

[0.1.0]: https://github.com/koxudaxi/ryjin/releases/tag/v0.1.0
