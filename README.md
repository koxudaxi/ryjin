# ryjin

<p align="center">
  <img src="https://raw.githubusercontent.com/koxudaxi/ryjin/main/docs/assets/ryjin-banner.png" alt="The ryjin banner, a snake encircled by thunder drums and lightning bolts" width="480">
</p>

⚡️ **ryjin** (from Raijin, 雷神, the Japanese god of thunder and lightning, with **R**ust + P**y**thon) is an extremely fast drop-in `pytest` and `unittest` test runner with built-in parallel execution and coverage.

📚 [Documentation](https://ryjin.koxudaxi.dev/) · 🚀 [Getting started](https://ryjin.koxudaxi.dev/getting-started/) · ⚖️ [Comparison](https://ryjin.koxudaxi.dev/comparison/) · ⚡️ [Debugging](https://ryjin.koxudaxi.dev/debugging/) · 🤖 [Coding agents](https://ryjin.koxudaxi.dev/coding-agents/) · ⌨️ [CLI reference](https://ryjin.koxudaxi.dev/cli-reference/)

[![PyPI](https://img.shields.io/pypi/v/ryjin)](https://pypi.org/project/ryjin/) [![Python versions](https://img.shields.io/pypi/pyversions/ryjin)](https://pypi.org/project/ryjin/) [![CI](https://github.com/koxudaxi/ryjin/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/koxudaxi/ryjin/actions/workflows/ci.yml) [![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](https://github.com/koxudaxi/ryjin/blob/main/LICENSE)

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/koxudaxi/ryjin/main/docs/assets/benchmark-dark.svg">
    <img alt="Benchmarks comparing ryjin and pytest -n auto --cov across pypa/packaging, pallets/click, fastapi/fastapi, and encode/django-rest-framework" src="https://raw.githubusercontent.com/koxudaxi/ryjin/main/docs/assets/benchmark-light.svg" width="720">
  </picture>
</p>
<p align="center"><i>Measuring parallel test execution with line coverage across <code>packaging</code>, <code>click</code>, <code>fastapi</code>, and <code>django-rest-framework</code> (<a href="https://ryjin.koxudaxi.dev/comparison/">methodology &amp; benchmarks</a>).</i></p>

- ⚡️ **Fast parallel execution** with fixture-scope grouping, direct sync and function-scoped `asyncio` calls, and a warm daemon with clean background prewarming
- 🐍 **Drop-in `pytest` & `unittest` compatibility** — unknown flags, `--pdb`, `-s`, and custom plugins pass straight through, with isolated daemons across parallel `git worktree` checkouts
- 🧩 **One binary instead of a plugin stack** — `xdist`, `cov`, `diff-cov`, `testmon`, `split`, `timeout`, `randomly`, `rerunfailures`, `env`/`dotenv`, `junitxml`, `ctrf`, and `[tool.uv.workspace]` built in
- 📸 **Parallel-safe snapshots** via zero-dependency `ryjin.snapshot`, atomic AST patching, and `syrupy` / [inline-snapshot](https://15r10nk.github.io/inline-snapshot/) coexistence
- 🤖 **Built for coding agents & parallel `git worktree` workflows** with compact `--llm --locals` JSONL, `--expect-red` TDD validation, `--require-tests`, `ryjin init`, `ryjin daemon list` / `stop --all`, and `RyjinCapability`
- 🔬 **No-edit live probing & DAP** (`--probe`, `ryjin watch --dap`, `ryjin dev`, `ryjin attach`) without inserting `print()` statements or restarting running apps
- 🧬 **Modern Python 3.11–3.15 & free-threading ready** — built on [PEP 669](https://peps.python.org/pep-0669/) (3.12+ `sys.monitoring` low-overhead coverage, probes, and DAP; 3.11 `sys.settrace` fallback for coverage and probes), [PEP 734](https://peps.python.org/pep-0734/) (3.14+ sub-interpreters), [PEP 768](https://peps.python.org/pep-0768/) (3.14+ `sys.remote_exec` live attach), [PEP 703](https://peps.python.org/pep-0703/) (`3.14t`/`3.15t` free-threaded Python), and [PEP 810](https://peps.python.org/pep-0810/) (3.15 `lazy import` static analysis)

## 🚀 Quick start

Prebuilt wheels ship for Linux, macOS, and Windows with no Rust toolchain required:

```console
$ uvx ryjin                   # uses pytest in your project environment
$ uvx --with pytest ryjin     # or bundle pytest on demand
$ uv tool install ryjin
$ pip install "ryjin[pytest]" # or `pip install ryjin` when pytest is already installed
```

Omitted subcommands run your suite directly (`ryjin` equals `ryjin run`). On Python 3.14+ it
selects sub-interpreters (`subinterp`), falling back cleanly to copy-on-write `fork` on POSIX or
isolated `spawn` subprocess workers on Windows and multi-threaded processes:

```console
$ ryjin -n auto --cov --cov-report=term-missing
$ ryjin --diff-cov --diff-cov-fail-under 90
$ ryjin --durations 10 --durations-min 0.01
$ ryjin --affected
$ ryjin -x
$ ryjin --lf
$ ryjin --ff
$ ryjin --cold -n 2 --shard 1/4 --cov
$ ryjin tests/test_orders.py --expect-red --llm --locals
$ ryjin --probe pkg.orders:compute_total --vars amount,discount --llm
$ ryjin --snapshot-update -n auto
```

## 🧩 One binary instead of a plugin stack

| Concern | Separate setup | Built into ryjin |
| --- | --- | --- |
| Parallel execution | `pytest-xdist` | `-n N` / `-n auto` with fixture-scope grouping and chunked work queues |
| Coverage & diff coverage | `pytest-cov` / `diff-cover` | `--cov`, `--cov-report` (`term`, `term-missing`, `xml`, `lcov`, `json`), `--cov-fail-under`, `--diff-cov`, `--diff-cov-fail-under` |
| Incremental selection | `pytest-testmon` | `--affected` transitive reverse-import closure and semantic early cutoff |
| CI sharding | `pytest-split` | `--shard M/N` and `--splits N --group M` with duration-weighted buckets |
| Hard timeouts | `pytest-timeout` | `--timeout SEC` wall-clock enforcement in the Rust supervisor |
| Order randomization | `pytest-randomly` | `--randomly-seed` preserving stateful module order |
| Flaky test retries | `pytest-rerunfailures` | `--reruns`, `--reruns-delay`, `--only-rerun`, and `@pytest.mark.flaky` with fixture reset |
| CI reports & timings | `junitxml` / `pytest-json-ctrf` | Atomic supervisor-aggregated `--junitxml` (`xunit2`), `--ctrf` JSON, and `--durations` |
| Environment loading | `pytest-env` / `pytest-dotenv` | Parent-host pre-applied `env` (`D:`, `R:`, `{VAR}`) and `env_files` with warm-daemon diff/restore |
| Workspaces | custom loop scripts | Isolated `[tool.uv.workspace]` member execution with unified report aggregation |
| Agent & CI output | custom formatters | `--llm`, `--llm-full-tb`, `--expect-red`, `--locals`, first-party elision, and secret redaction |

## 🤖 Snapshots & coding agents

Use the built-in `ryjin.snapshot` helper with `--snapshot-update` (loop/parametrize conflicts are
rejected without modifying files). If your project uses
[inline-snapshot](https://15r10nk.github.io/inline-snapshot/) (a Python plugin that writes and
updates inline assertion expectations directly inside test source files), ryjin skips loading its
plugin when no empty `snapshot()` or active mode is present, serializes file-grouped write-backs
for `create`/`fix`/`update`, and forwards `review` to `pytest`.

```python
from ryjin import snapshot

def test_total() -> None:
    assert {"total": 42} == snapshot({"total": 42})
```

[Pydantic AI](https://ai.pydantic.dev/) (`pydantic-ai`, optional) is a type-safe Python agent
framework for building tool-using LLM applications. Wire `RyjinCapability` straight into an
`Agent` for Red-Green-Verify tooling with zero required runtime dependencies:

```python
from pydantic_ai import Agent
from ryjin.pydantic_ai import RyjinCapability

agent = Agent("anthropic:claude-sonnet-4-5", capabilities=[RyjinCapability()])
```

Drop this snippet into `AGENTS.md` or a TDD skill for Claude Code, Codex, Antigravity, or
[`obra/superpowers`](https://github.com/obra/superpowers):

```markdown
## TDD with ryjin

1. **RED**: Write a failing test, then run `ryjin <target> --expect-red --llm --locals`.
   - Exit `0` (`"red_status": "valid_red"`): confirm failure locals, then implement.
   - Exit `1` (`"bad_red"` or `"unexpected_green"`): fix the test first; do not edit app code.
2. **GREEN**: Write the minimal fix and run `ryjin --lf --llm --locals`.
   - Do not add `print()` calls; inspect state with `ryjin --probe <mod:qualname> --llm`.
3. **VERIFY**: Run `ryjin --affected --llm` to confirm related tests stay green.
```

## ⚡️ In CI & pre-commit

Use the official composite GitHub Action to install the prebuilt wheel, cache `.ryjin_cache`, and
run your suite in cold mode with parallel workers, coverage, and CI reports:

```yaml
- uses: koxudaxi/ryjin@v0.5.12
  with:
    args: --cold -n auto --cov --cov-report=xml:coverage.xml --junitxml=junit.xml --ctrf=ctrf.json --reruns 1 --timeout 300
```

Run affected tests on staged files via
[`koxudaxi/ryjin-pre-commit`](https://github.com/koxudaxi/ryjin-pre-commit) (it prefers your
project's `./.venv` over pre-commit's isolated environment and exits `0` on semantic early cutoff
or zero affected tests):

```yaml
repos:
  - repo: https://github.com/koxudaxi/ryjin-pre-commit
    rev: v0.5.12
    hooks:
      - id: ryjin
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
- [Getting started](https://ryjin.koxudaxi.dev/getting-started/) — warm vs cold modes, coverage, `--diff-cov`, sharding, and `--affected`.
- [Comparison & benchmarks](https://ryjin.koxudaxi.dev/comparison/) — methodology, 3-suite results, and runner comparison matrix.
- [Debugging & live probing](https://ryjin.koxudaxi.dev/debugging/) — `--locals`, `--probe`, `watch --dap`, `dev`, and `attach`.
- [Coding agents](https://ryjin.koxudaxi.dev/coding-agents/) — `--llm` JSONL, `--expect-red`, secret redaction, and `RyjinCapability`.
- [CLI reference](https://ryjin.koxudaxi.dev/cli-reference/) — every subcommand, option, and exit code.
- [Architecture](https://ryjin.koxudaxi.dev/architecture/) — crate map, execution backends, `sys.monitoring` isolation, and where the name comes from.

See the [Changelog](https://github.com/koxudaxi/ryjin/blob/main/CHANGELOG.md) for releases.
ryjin is licensed under the [MIT license](https://github.com/koxudaxi/ryjin/blob/main/LICENSE).
