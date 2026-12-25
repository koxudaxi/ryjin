# ryjin

<p align="center">
  <img src="https://raw.githubusercontent.com/koxudaxi/ryjin/main/docs/assets/ryjin-banner.png" alt="The ryjin banner, a snake encircled by thunder drums and lightning bolts" width="480">
</p>

ryjin (**R**ust + P**y**thon + **Raijin**) is a formally verified, drop-in `pytest` and `unittest`
execution engine built on [heki](https://github.com/koxudaxi/heki) (`heki_ast`, `heki_env`,
`heki_semantic`). It consolidates `pytest` and seven common plugins (`pytest-xdist`, `pytest-cov`,
`pytest-testmon`, `pytest-split`, `pytest-timeout`, `pytest-randomly`, and CI / `--llm` failure
annotations) into a single wheel with zero required Python dependencies.

`uvx ryjin` runs your existing test suite with no configuration. Pass `--llm --locals` for
token-efficient JSONL failures with redacted locals, `--probe` for targeted `sys.monitoring`
capture without editing code, or `ryjin watch --dap` for interactive debugging.

[Documentation](https://ryjin.koxudaxi.dev/) · [Getting started](https://ryjin.koxudaxi.dev/getting-started/) · [Debugging](https://ryjin.koxudaxi.dev/debugging/) · [Coding agents](https://ryjin.koxudaxi.dev/coding-agents/) · [CLI reference](https://ryjin.koxudaxi.dev/cli-reference/) · [Lean 4 Proofs](https://github.com/koxudaxi/ryjin/blob/main/specs/RyjinSpecs.lean)

[![PyPI](https://img.shields.io/pypi/v/ryjin)](https://pypi.org/project/ryjin/) [![Python versions](https://img.shields.io/pypi/pyversions/ryjin)](https://pypi.org/project/ryjin/) [![CI](https://github.com/koxudaxi/ryjin/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/koxudaxi/ryjin/actions/workflows/ci.yml) [![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](https://github.com/koxudaxi/ryjin/blob/main/LICENSE)

## Quick start

ryjin ships prebuilt wheels for Linux, macOS, and Windows with no Rust toolchain required. Install
or run it directly in any repository that already has `pytest`:

```console
$ uv tool install ryjin
$ pip install ryjin
$ uvx ryjin
```

When no subcommand is given, ryjin runs your suite directly (`ryjin` is equivalent to `ryjin run`).
On Python 3.14+ it auto-selects the fork-free sub-interpreter backend (`subinterp`,
`concurrent.interpreters` with isolated heaps across Linux, macOS, and Windows); on Python 3.11-3.13,
it uses copy-on-write `fork` on POSIX or isolated parallel `spawn` subprocess workers on Windows and
when parent threads > 1 (`--backend {auto,subinterp,fork,spawn}`). Static AST analysis also routes
OS-process-global mutations and single-phase C-extensions to process-isolated backends.

```console
$ uvx ryjin -n auto --cov --cov-report=term-missing
$ uvx ryjin --affected
$ uvx ryjin --affected origin/main
$ uvx ryjin --cold -n 2 --shard 1/4 --cov
$ uvx ryjin --llm --locals
$ uvx ryjin --probe pkg.orders:compute_total --vars amount,discount --llm
$ uvx ryjin --snapshot-update -n auto
```

Unknown third-party flags, `--pdb`, `-s`, and IDE runners (`vscode_pytest`, `_jb_pytest_runner.py`)
pass straight through to single-process `pytest`.

## One binary instead of a plugin stack

| Concern | Separate setup | Built into ryjin |
| --- | --- | --- |
| Parallel execution | `pytest-xdist` | `-n N` / `-n auto` with fixture-scope grouping, a chunked work queue, and the sub-interpreter backend |
| Coverage | `pytest-cov` | `--cov`, `--cov-report` (`term`, `term-missing`, `xml`, `lcov`, `json`), `--cov-fail-under` via `sys.monitoring` |
| Incremental selection | `pytest-testmon` | `--affected` transitive reverse-import closure plus dynamic edges and semantic early cutoff |
| CI sharding | `pytest-split` | `--shard M/N` and `--splits N --group M` with duration-weighted sharding |
| Hard timeouts | `pytest-timeout` | `--timeout SEC` wall-clock enforcement in the Rust supervisor |
| Order randomization | `pytest-randomly` | `--randomly-seed` preserving stateful module order |
| Agent & CI output | custom formatters | `--llm`, `--llm-full-tb`, `--locals`, and first-party frame elision with secret redaction |

## Built for coding agents and debugging

ryjin eliminates repetitive edit-run-add-`print` cycles for both people and coding agents:

- **One-shot failures with locals**: `--llm --locals` emits compact JSONL with first-party
  traceback frames, redacted local variables, and zero re-execution.
- **No-edit live probing**: `--probe module:qualname` or `--probe file.py:line` uses
  `sys.monitoring` (`PROBE_TOOL_ID = 3`) restricted to the target `CodeType`, disabling itself
  after `--max-hits` so non-target code runs at native speed.
- **Snapshot testing**: use the zero-dependency built-in `from ryjin import snapshot` with
  `ryjin --snapshot-update` for parallel-safe updates patched atomically via `heki_ast`
  (loop/parametrize conflicts are rejected without modifying source files). Repositories using
  third-party `inline-snapshot` get automatic `--inline-snapshot=disable` optimization when no
  empty `snapshot()` call is present, file-affinity grouping with serialized write-backs for
  `create`/`fix`/`update`, and passthrough for `review`.
- **Interactive watch & DAP**: `ryjin watch --dap --break-on-fail` debounces edits with semantic
  early cutoff and serves an embedded Debug Adapter Protocol endpoint (`DEBUGGER_ID = 0`).
- **App supervisor & live attach**: `ryjin dev --cmd "python -m app"` runs background affected
  tests alongside your app, and `ryjin attach <pid> --probe ...` inspects running Python 3.14+
  processes via `PEP 768` (`sys.remote_exec`), with an authenticated `ryjin dev` loopback fallback
  when OS policy denies task-port access.
- **Pydantic AI V2 integration**: the wheel bundles `ryjin.pydantic_ai.RyjinCapability` (zero
  required dependencies; `pydantic-ai` is optional) exposing `ryjin_test`, `ryjin_probe`, and a
  post-edit hook.

```python
from ryjin import snapshot

def test_total() -> None:
    assert {"total": 42} == snapshot({"total": 42})
```

```python
from pydantic_ai import Agent
from ryjin.pydantic_ai import RyjinCapability

agent = Agent("anthropic:claude-sonnet-4-5", capabilities=[RyjinCapability()])
```

## Formal verification

Six pure optimizations are machine-checked in Lean 4.15.0 in
[specs/RyjinSpecs.lean](https://github.com/koxudaxi/ryjin/blob/main/specs/RyjinSpecs.lean)
with `0` errors and `0` `sorry`:

| Optimization | Formal guarantee |
| --- | --- |
| Direct call fast path | Identical outcome and state as the standard pytest protocol when no custom hook is registered and all parameters are direct identity projections |
| Lazy Cartesian parameter slicing | Outer-axis chunk expansion equals eager single-core expansion |
| 3-valued static `-k`/`-m` filter | Zero missed tests (a static false result implies runtime false) |
| Zero-`assert` AST bypass | Assertion rewriting is the identity function when a module contains no `assert` |
| Fixture-scope grouping & chunked work queue | Exact flattened item completeness with zero cross-worker fixture collision |
| Semantic early cutoff | Equal semantic AST hash implies identical runtime effects while preserving class-field and signature annotations |

## Commands

```console
$ ryjin collect tests/               # zero-import static AST test and fixture discovery
$ ryjin affected --changed a.py      # transitive affected test files
$ ryjin doctor                       # static audit for global mutations, C-extensions, and zero-assert files
$ ryjin plan -n 4 --shard 1/4        # preview backend, static -k/-m pruning, and duration-weighted shards
$ ryjin daemon status                # inspect the persistent warm daemon
$ ryjin watch --dap --break-on-fail  # debounced watch loop with embedded DAP server
$ ryjin dev --cmd "python app.py"    # supervise app alongside background affected tests
$ ryjin attach 12345 --probe mod:fn  # attach a one-shot PEP 768 probe to a live Python 3.14+ process
```

## In CI

Run ryjin in cold mode inside CI to skip daemon persistence while keeping parallel workers,
sharding, coverage, and hard timeouts:

```yaml
- name: Run tests
  run: uvx ryjin --cold -n auto --cov --cov-report=xml:coverage.xml --timeout 300
```

Verify parity against upstream `pytest` with the bundled differential oracle:

```console
$ python3 scripts/diff_oracle.py --ryjin target/release/ryjin --repo /path/to/repo
```

## Documentation

The documentation is at [ryjin.koxudaxi.dev](https://ryjin.koxudaxi.dev/), with an index for
language models at [llms.txt](https://ryjin.koxudaxi.dev/llms.txt).

- [Installation](https://ryjin.koxudaxi.dev/installation/) covers `uv`, `pipx`, `pip`, supported platforms, and building from source.
- [Getting started](https://ryjin.koxudaxi.dev/getting-started/) runs ryjin on an existing suite, explains warm vs cold modes, and configures coverage, sharding, and `--affected`.
- [Debugging and live probing](https://ryjin.koxudaxi.dev/debugging/) walks through `--locals`, `--probe`, `ryjin watch --dap`, `ryjin dev`, and `ryjin attach`.
- [Coding agents](https://ryjin.koxudaxi.dev/coding-agents/) documents `--llm` JSONL output, secret redaction, and `RyjinCapability` for Pydantic AI V2.
- [CLI reference](https://ryjin.koxudaxi.dev/cli-reference/) lists every subcommand, option, and exit code.
- [Architecture and proofs](https://ryjin.koxudaxi.dev/architecture/) explains the Rust crate map, execution backends, `sys.monitoring` slot isolation, and Lean 4 proofs.

The [Changelog](https://github.com/koxudaxi/ryjin/blob/main/CHANGELOG.md) lists every release.
ryjin is licensed under the [MIT license](https://github.com/koxudaxi/ryjin/blob/main/LICENSE).
