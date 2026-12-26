# ryjin

<p align="center">
  <img src="https://raw.githubusercontent.com/koxudaxi/ryjin/main/docs/assets/ryjin-banner.png" alt="The ryjin banner, a snake encircled by thunder drums and lightning bolts" width="480">
</p>

⚡️ **ryjin** (**R**ust + P**y**thon + **Raijin**) is a fast drop-in `pytest` and `unittest`
execution engine built on [heki](https://github.com/koxudaxi/heki). It consolidates `pytest` and
common plugins into a single wheel with zero required Python dependencies.

📚 [Documentation](https://ryjin.koxudaxi.dev/) · 🚀 [Getting started](https://ryjin.koxudaxi.dev/getting-started/) · ⚡️ [Debugging](https://ryjin.koxudaxi.dev/debugging/) · 🤖 [Coding agents](https://ryjin.koxudaxi.dev/coding-agents/) · ⌨️ [CLI reference](https://ryjin.koxudaxi.dev/cli-reference/)

[![PyPI](https://img.shields.io/pypi/v/ryjin)](https://pypi.org/project/ryjin/) [![Python versions](https://img.shields.io/pypi/pyversions/ryjin)](https://pypi.org/project/ryjin/) [![CI](https://github.com/koxudaxi/ryjin/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/koxudaxi/ryjin/actions/workflows/ci.yml) [![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](https://github.com/koxudaxi/ryjin/blob/main/LICENSE)

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/koxudaxi/ryjin/main/docs/assets/benchmark-dark.svg">
    <img alt="FastAPI test suite benchmark comparing ryjin and pytest wall-clock times" src="https://raw.githubusercontent.com/koxudaxi/ryjin/main/docs/assets/benchmark-light.svg" width="720">
  </picture>
</p>
<p align="center"><i>Running the FastAPI test suite (3,591 passed, 4 skipped) with line coverage on Python 3.14 (8 workers). <b>2.7x faster</b> than pytest + xdist + cov (13.07s with <code>--cov-config=/dev/null</code>) and <b>4.6x faster</b> than pytest + cov.</i></p>

- ⚡️ **Fast parallel execution** with fixture-scope grouping, a chunked work queue, and a persistent warm daemon
- 🐍 **Drop-in `pytest` & `unittest` compatibility** — unknown flags, `--pdb`, `-s`, and IDE runners pass straight through
- 🧩 **One binary instead of a plugin stack** — `xdist`, `cov`, `testmon`, `split`, `timeout`, `randomly`, `rerunfailures`, `env`/`dotenv`, `junitxml`, and `ctrf` built in
- 📸 **Parallel-safe snapshots** via zero-dependency `ryjin.snapshot`, atomic AST patching, and `syrupy` / `inline-snapshot` coexistence
- 🤖 **Built for coding agents** with compact `--llm --locals` JSONL, secret redaction, and `RyjinCapability`
- 🔬 **No-edit live probing & DAP** via `sys.monitoring` (`--probe`, `ryjin watch --dap`, `ryjin dev`, `ryjin attach`)

## 🚀 Quick start

Prebuilt wheels ship for Linux, macOS, and Windows with no Rust toolchain required:

```console
$ uvx ryjin
$ uv tool install ryjin
$ pip install ryjin
```

Omitted subcommands run your suite directly (`ryjin` equals `ryjin run`). On Python 3.14+ it
selects sub-interpreters (`subinterp`), falling back cleanly to copy-on-write `fork` on POSIX or
isolated `spawn` subprocess workers on Windows and multi-threaded processes:

```console
$ ryjin -n auto --cov --cov-report=term-missing
$ ryjin --affected
$ ryjin -x
$ ryjin --lf
$ ryjin --ff
$ ryjin --cold -n 2 --shard 1/4 --cov
$ ryjin --llm --locals
$ ryjin --probe pkg.orders:compute_total --vars amount,discount --llm
$ ryjin --snapshot-update -n auto
```

## 🧩 One binary instead of a plugin stack

| Concern | Separate setup | Built into ryjin |
| --- | --- | --- |
| Parallel execution | `pytest-xdist` | `-n N` / `-n auto` with fixture-scope grouping and chunked work queues |
| Coverage | `pytest-cov` | `--cov`, `--cov-report` (`term`, `term-missing`, `xml`, `lcov`, `json`), `--cov-fail-under` |
| Incremental selection | `pytest-testmon` | `--affected` transitive reverse-import closure and semantic early cutoff |
| CI sharding | `pytest-split` | `--shard M/N` and `--splits N --group M` with duration-weighted buckets |
| Hard timeouts | `pytest-timeout` | `--timeout SEC` wall-clock enforcement in the Rust supervisor |
| Order randomization | `pytest-randomly` | `--randomly-seed` preserving stateful module order |
| Flaky test retries | `pytest-rerunfailures` | `--reruns`, `--reruns-delay`, `--only-rerun`, and `@pytest.mark.flaky` with fixture reset |
| CI reports | `junitxml` / `pytest-json-ctrf` | Atomic supervisor-aggregated `--junitxml` (`xunit2`) and `--ctrf` JSON |
| Environment loading | `pytest-env` / `pytest-dotenv` | Parent-host pre-applied `env` (`D:`, `R:`, `{VAR}`) and `env_files` with warm-daemon diff/restore |
| Agent & CI output | custom formatters | `--llm`, `--llm-full-tb`, `--locals`, first-party elision, and secret redaction |

## 🤖 Snapshots & coding agents

Use the built-in `ryjin.snapshot` helper with `--snapshot-update` (loop/parametrize conflicts are
rejected without modifying files), or wire `RyjinCapability` into Pydantic AI V2 (`pydantic-ai` is
optional):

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

## ⚡️ In CI

Use the official composite GitHub Action to install the prebuilt wheel, cache `.ryjin_cache`, and
run your suite in cold mode with parallel workers, coverage, and CI reports:

```yaml
- uses: koxudaxi/ryjin@v0.3.0
  with:
    args: --cold -n auto --cov --cov-report=xml:coverage.xml --junitxml=junit.xml --ctrf=ctrf.json --reruns 1 --timeout 300
```

Verify exact pass/fail/skip parity against upstream `pytest` with
`python3 scripts/diff_oracle.py --ryjin target/release/ryjin --repo /path/to/repo`.

## ✅ Ecosystem conformance

Weekly CI in [`.github/workflows/conformance.yml`](https://github.com/koxudaxi/ryjin/blob/main/.github/workflows/conformance.yml)
runs `scripts/diff_oracle.py` (`DIFFS = 0` gate) against upstream `pytest` across these pinned
suites:

| Suite | Target | Status gate |
| --- | --- | --- |
| `iniconfig` | `testing` | `diff_oracle.py` (`DIFFS = 0`) |
| `tomli` | `tests` | `diff_oracle.py` (`DIFFS = 0`) |
| `pluggy` | `testing` | `diff_oracle.py` (`DIFFS = 0`) |
| `packaging` | `tests` | `diff_oracle.py` (`DIFFS = 0`) |
| `click` | `tests` | `diff_oracle.py` (`DIFFS = 0`) |
| `dirty-equals` | `tests` | `diff_oracle.py` (`DIFFS = 0`) |
| `httpx` | `tests` | `diff_oracle.py` (`DIFFS = 0`) |

## 📚 Documentation

Full documentation lives at [ryjin.koxudaxi.dev](https://ryjin.koxudaxi.dev/) (LLM index:
[llms.txt](https://ryjin.koxudaxi.dev/llms.txt)).

- [Installation](https://ryjin.koxudaxi.dev/installation/) — `uv`, `pipx`, `pip`, supported platforms, and source builds.
- [Getting started](https://ryjin.koxudaxi.dev/getting-started/) — warm vs cold modes, coverage, sharding, and `--affected`.
- [Debugging & live probing](https://ryjin.koxudaxi.dev/debugging/) — `--locals`, `--probe`, `watch --dap`, `dev`, and `attach`.
- [Coding agents](https://ryjin.koxudaxi.dev/coding-agents/) — `--llm` JSONL, secret redaction, and `RyjinCapability`.
- [CLI reference](https://ryjin.koxudaxi.dev/cli-reference/) — every subcommand, option, and exit code.
- [Architecture](https://ryjin.koxudaxi.dev/architecture/) — crate map, execution backends, and `sys.monitoring` isolation.

See the [Changelog](https://github.com/koxudaxi/ryjin/blob/main/CHANGELOG.md) for releases.
ryjin is licensed under the [MIT license](https://github.com/koxudaxi/ryjin/blob/main/LICENSE).
