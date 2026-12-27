# Comparison & Benchmarks

Every benchmark below compares `ryjin` and upstream `pytest` with the same worker count
(`-n auto`) and the same Python interpreter — no single-core comparisons. Results are reported
both with line coverage (`--cov`) and without coverage. Parity is verified first with
`scripts/diff_oracle.py` (`DIFFS = 0`).

## Environment & methodology

- **Hardware**: Apple M6 (12 cores, `-n auto` = 12 workers)
- **Python**: CPython `3.14.10` (`macOS-27.2.1-arm64-arm-64bit-Mach-O`)
- **`ryjin`**: `0.4.0` (`target/dist/ryjin`)
- **Upstream tooling**: `pytest-xdist 3.9.0`, `pytest-cov 7.1.0`, `coverage 7.18.0` (`pytest 9.2.0` on
  `packaging` and `click`; `pytest 9.1.1` on `fastapi`)
- **Coverage mode**: Line-only coverage (`--cov-config=/dev/null` passed to both `ryjin` and `pytest-cov`)
- **Filesystem warmup**: One untimed pass per tool runs before timing so OS page caches and bytecode are warm
- **Cold runs**: `.ryjin_cache`, `.pytest_cache`, and `.coverage` are deleted before every cold run; commands rotate in interleaved order across 5 rounds
- **Warm runs**: One priming run starts the persistent daemon, then 5 consecutive runs are timed
- **Metric**: Median of 5+ runs wall-clock time (seconds, lower is better); generated locally by `scripts/update_benchmarks.py`

### Pinned repositories

| Suite | Commit | Invocation filter | Verified parity (`diff_oracle.py`) |
| --- | --- | --- | --- |
| `pypa/packaging` | `51b50e70b51e377dd3f3de6eb32abffb73918c67` | `--ignore=tests/property` | `64,243 passed, 0 failed, 1 skipped` (`DIFFS = 0`) |
| `pallets/click` | `5e7fe86fc6bc30ede57c446953a49ed45e5140aa` | `-m "not stress"` | `2,698 passed, 0 failed, 27 skipped` (`DIFFS = 0`) |
| `fastapi/fastapi` | `a2041abbd9a840b67d3e0567852ac548303bbdde` | `pytest-xdist` uses `--dist loadgroup` | `5,258 passed, 0 failed, 21 skipped` (`DIFFS = 0`) |

> Note on `fastapi/fastapi`: `pytest-xdist` required `--dist loadgroup` to avoid a parallel file
> race in `tests/test_tutorial/test_static_files/test_tutorial001.py` (`static/sample.txt`) when
> `addopts` was cleared.

## Three-suite results (`-n auto --cov`)

On Python 3.14+, `coverage.py` defaults to `COVERAGE_CORE=sysmon` (`sys.monitoring`). The
`COVERAGE_CORE=ctrace` column is shown explicitly for comparison against the legacy C tracer.
Cold `ryjin` runs provide the apples-to-apples comparison against fresh `pytest` runs, while warm
`ryjin` runs reflect repeated local development and coding-agent iterations with a pre-warmed
daemon.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/koxudaxi/ryjin/main/docs/assets/benchmark-dark.svg">
    <img alt="Benchmark comparing ryjin and pytest -n auto --cov across packaging, click, and fastapi" src="https://raw.githubusercontent.com/koxudaxi/ryjin/main/docs/assets/benchmark-light.svg" width="720">
  </picture>
</p>

| Suite | `ryjin --cov` (cold) | `pytest -n auto --cov` (`COVERAGE_CORE=sysmon`) | `pytest -n auto --cov` (`COVERAGE_CORE=ctrace`) | Cold speedup (vs `sysmon` / `ctrace`) | `ryjin --cov` (warm) | Warm speedup (vs `sysmon` / `ctrace`) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `pypa/packaging` | 4.91s | 11.99s | 18.11s | **2.4×** / 3.7× | **2.62s** | **4.6×** / 6.9× |
| `pallets/click` | 1.14s | 2.90s | 3.99s | **2.5×** / 3.5× | **0.82s** | **3.5×** / 4.9× |
| `fastapi/fastapi` | 8.65s | 13.87s | 15.20s | **1.6×** / 1.8× | **6.86s** | **2.0×** / 2.2× |

### Time breakdown: pure test execution vs. runner & coverage overhead

Each bar in the chart above splits total wall-clock time into two segments:

- **Pure test & fixture execution (light base)** — critical-path time spent inside test functions and
  fixture setup/call/teardown across 12 workers with coverage disabled (measured per worker via
  `RYJIN_BENCH_METRICS=1` with warm duration-weighted scheduling enabled).
- **Runner, collection & `--cov` overhead (solid)** — total wall-clock time minus pure test
  execution: interpreter startup, collection, worker dispatch/IPC, hook framing, coverage tracing,
  and report merging.

This highlights Amdahl's law across different test workloads. On matrix and CLI suites
(`packaging`, `click`), runner and coverage overhead accounts for **86–95%** of `pytest`'s total
wall-clock time. On `fastapi/fastapi`, the `6.02s` no-coverage pure-execution floor accounts for
**87.8%** of `ryjin`'s warm `--cov` runtime (`6.86s`) — FastAPI, Pydantic V2, Starlette ASGI, and
Trio test work dominates, while `ryjin` cuts the remaining runner and coverage overhead from
`7.85s` (`sysmon`) / `9.18s` (`ctrace`) down to **`0.84s`** (**9.3×** / **10.9×** smaller).

| Suite | Pure test & fixture execution (12-worker floor) | `ryjin --cov` (warm) overhead | `ryjin --cov` (cold) overhead | `pytest --cov` (`sysmon`) overhead | `pytest --cov` (`ctrace`) overhead | Warm overhead reduction (vs `sysmon` / `ctrace`) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `pypa/packaging` | 1.63s | **0.99s** | 3.28s | 10.36s | 16.48s | **10.5×** / 16.6× |
| `pallets/click` | 0.17s | **0.65s** | 0.97s | 2.73s | 3.82s | **4.2×** / 5.9× |
| `fastapi/fastapi` | 6.02s | **0.84s** | 2.63s | 7.85s | 9.18s | **9.3×** / 10.9× |

## Three-suite results without coverage (`-n auto`)

Median of 5+ runs wall-clock time measured on the same Apple M6 machine (`-n auto` = 12 workers,
CPython `3.14.10`, `-o addopts=`, no `--cov` flag). On `pallets/click`, `pytest` prints
`2,698 passed, 25 skipped, 2 xfailed`; `ryjin` combines `skipped` and `xfailed` as `27 skipped`.

| Suite | `ryjin` (cold) | `pytest -n auto` | Cold speedup | `ryjin` (warm) | Warm speedup |
| --- | ---: | ---: | ---: | ---: | ---: |
| `pypa/packaging` | 4.77s | 11.53s | **2.4×** | **2.48s** | **4.6×** |
| `pallets/click` | 1.00s | 2.66s | **2.7×** | **0.68s** | **3.9×** |
| `fastapi/fastapi` | 6.59s | 11.86s | **1.8×** | **6.54s** | **1.8×** |

## Async I/O & enterprise database / ORM suites

Verified on the same Apple M6 machine (`CPython 3.14.10`) using `scripts/diff_oracle.py` (`-n 4`,
`DIFFS = 0` across cold and warm runs) to validate real-world async networking, ASGI servers,
process-isolated DB fixtures, DDL column/schema migrations, and ORM transactions.

| Suite | Commit | Workload | Tests | `pytest` (serial oracle) | `ryjin` cold (`-n 4`) | `ryjin` warm (`-n 4`) | Parity |
| --- | --- | --- | ---: | ---: | ---: | ---: | --- |
| `agronholm/anyio` | `ba743cf` | AsyncIO / Trio networking, signals, TLS, subprocesses | 4,991 | 75.42s | 19.77s | **19.44s** | `DIFFS = 0` |
| `Kludex/starlette` | `a82d635` | ASGI streaming, WebSockets, forms, middleware | 1,449 | 5.50s | 2.55s | **1.90s** | `DIFFS = 0` |
| `encode/httpx` | `e347fb5` | HTTP/1.1 & HTTP/2 client, fixed-port Uvicorn session server | 1,418 | 3.17s | 2.54s | **1.78s** | `DIFFS = 0` |
| `Kludex/uvicorn` | `2a9369d` | ASGI server, TLS, reloads, conditional coverage (`100.0%`) | 1,461 | 24.51s | 28.02s | 27.91s | `DIFFS = 0` |
| `omnilib/aiosqlite` | `9b127ce` | `unittest.IsolatedAsyncioTestCase` SQLite (`--pyargs` & file) | 30 | 0.43s | 0.69s | 0.53s | `DIFFS = 0` |
| `tortoise/tortoise-orm` | `222aefa` | Async ORM joins, transactions, migrations (`aiosqlite`) | 2,553 | 7.67s | 3.22s | **2.05s** | `DIFFS = 0` |
| `sqlalchemy/alembic` | `a7db0e4` | Schema/column DDL migrations, `ALTER TABLE`, autogenerate | 2,219 | 6.13s | 3.31s | **2.61s** | `DIFFS = 0` |
| `encode/django-rest-framework` | `e95187f` | Django 6.1 ORM, `pytest-django` DB isolation, DRF `--cov` | 1,703 | 2.47s | 1.76s | **1.34s** | `DIFFS = 0` |
| `fastapi/sqlmodel` | `ce0f15b` | SQLAlchemy + Pydantic ORM columns, FastAPI CRUD `--cov` | 339 | 3.00s | 2.16s | **1.61s** | `DIFFS = 0` |

Notes:
- On `encode/httpx`, `ryjin --cold -n auto` finishes in `3.52s` (`--cov=httpx` in `3.62s`) by pinning
  the fixed-port `uvicorn.config.Config` session server to Worker 0, whereas `pytest -n auto` hangs
  indefinitely on port collision.
- On `Kludex/uvicorn`, `ryjin --cold -n auto --cov=uvicorn` passes with native
  `coverage_conditional_plugin` support at `100.0%` coverage (`3,820/3,820` statements, exit `0`)
  in `18.13s`; `test_lame_duck` accounts for the long single-test tail at `-n 4`.
- On `encode/django-rest-framework` (`8,487` covered lines) and `fastapi/sqlmodel` (`1,856` covered
  lines), `diff_oracle.py -n 4 --cov` matches `coverage.py` line-for-line, including PEP 649
  deferred `__annotate__` handling on Python 3.14+.
- On `fastapi/sqlmodel`, full-repo `ryjin --cold -n 1` preserves pytest's alphabetical collection
  order (`docs_src/` before `tests/`) and passes all `357` tests.

## Runner feature & compatibility matrix

Observed versions tested on the same machine against `pallets/click` (`-m "not stress"`,
`2,698 passed, 27 skipped` baseline). Note that `rustest` (`Apex-Engineers-Inc/rustest`) is a
Python test runner, distinct from the Rust `rstest` crate.

| Capability | `ryjin 0.4.0` | `pytest + xdist + cov` | `rustest 1.1.4` | `pytest-rs 0.0.18` | `karva 0.0.1a14` |
| --- | --- | --- | --- | --- | --- |
| `pluggy` & third-party `pytest` plugins | Yes (passthrough fallback for unknown flags) | Yes (reference implementation) | Partial | Partial | No (standalone runner) |
| `pallets/click` (`-m "not stress"`) | `2,698 passed, 27 skipped` (`DIFFS = 0`) | `2,698 passed, 27 skipped` (reference) | `2,693 passed, 5 errors` (`test_shell_completion.py`, `test_utils/{test_KeepOpenFile,test_LazyFile}.py`) | `2,696 passed, 2 failed` (`test_light_imports`, `test_path_dash_no_byteswarning`) | `9 passed, 2 failed, 2 errors` (`No module named 'pytest'`) |
| Prebuilt Windows wheels | Yes | Yes | Yes | No | Yes |
| Built-in line coverage (`--cov` / `--diff-cov`) | Yes (`sys.monitoring`) | Via `pytest-cov` | No | No | No |
| Incremental `--affected` & early cutoff | Yes | Via `pytest-testmon` | No | No | No |
| Live `--probe`, `--expect-red`, & `watch --dap` | Yes | No | No | No | No |

## Reproduce the parity check & timings

Refresh both SVG charts, this page, and generated docs locally before a release with:

```bash
python3 scripts/update_benchmarks.py --ryjin target/dist/ryjin
```

For warm timings, run one untimed priming command first to start and populate the persistent daemon, then time 5 consecutive runs and take the median. Note that `scripts/diff_oracle.py` is run without `--cov` (matching `.github/workflows/conformance.yml`) to verify exit-code and per-nodeid JUnit XML outcome parity (`DIFFS = 0`).

```bash
# pypa/packaging (with coverage)
python3 scripts/diff_oracle.py --ryjin target/dist/ryjin --repo /path/to/packaging -n 12 --ignore=tests/property --ignore-addopts tests
ryjin --cold -n auto --cov=packaging --cov-config=/dev/null --ignore=tests/property -o addopts= --no-progress tests
ryjin --warm -n auto --cov=packaging --cov-config=/dev/null --ignore=tests/property -o addopts= --no-progress tests  # priming run (untimed)
ryjin --warm -n auto --cov=packaging --cov-config=/dev/null --ignore=tests/property -o addopts= --no-progress tests  # warm timed run
COVERAGE_CORE=sysmon pytest -n auto --cov=packaging --cov-config=/dev/null --ignore=tests/property -o addopts= -q tests
COVERAGE_CORE=ctrace pytest -n auto --cov=packaging --cov-config=/dev/null --ignore=tests/property -o addopts= -q tests

# pallets/click (with coverage)
python3 scripts/diff_oracle.py --ryjin target/dist/ryjin --repo /path/to/click -n 12 -m "not stress" --ignore-addopts tests
ryjin --cold -n auto --cov=click --cov-config=/dev/null -m "not stress" -o addopts= --no-progress tests
ryjin --warm -n auto --cov=click --cov-config=/dev/null -m "not stress" -o addopts= --no-progress tests  # priming run (untimed)
ryjin --warm -n auto --cov=click --cov-config=/dev/null -m "not stress" -o addopts= --no-progress tests  # warm timed run
COVERAGE_CORE=sysmon pytest -n auto --cov=click --cov-config=/dev/null -m "not stress" -o addopts= -q tests
COVERAGE_CORE=ctrace pytest -n auto --cov=click --cov-config=/dev/null -m "not stress" -o addopts= -q tests

# fastapi/fastapi (with coverage)
ryjin --cold -n auto --cov=fastapi --cov-config=/dev/null -o addopts= --no-progress tests
ryjin --warm -n auto --cov=fastapi --cov-config=/dev/null -o addopts= --no-progress tests  # priming run (untimed)
ryjin --warm -n auto --cov=fastapi --cov-config=/dev/null -o addopts= --no-progress tests  # warm timed run
COVERAGE_CORE=sysmon pytest -n auto --dist loadgroup --cov=fastapi --cov-config=/dev/null -o addopts= -q tests
COVERAGE_CORE=ctrace pytest -n auto --dist loadgroup --cov=fastapi --cov-config=/dev/null -o addopts= -q tests

# Without coverage (-n auto)
# pypa/packaging
ryjin --cold -n auto --ignore=tests/property -o addopts= --no-progress tests
RYJIN_BENCH_METRICS=1 ryjin --warm -n auto --ignore=tests/property -o addopts= --no-progress tests  # priming run (untimed)
RYJIN_BENCH_METRICS=1 ryjin --warm -n auto --ignore=tests/property -o addopts= --no-progress tests  # warm timed run
pytest -n auto --ignore=tests/property -o addopts= -q tests

# pallets/click
ryjin --cold -n auto -m "not stress" -o addopts= --no-progress tests
RYJIN_BENCH_METRICS=1 ryjin --warm -n auto -m "not stress" -o addopts= --no-progress tests  # priming run (untimed)
RYJIN_BENCH_METRICS=1 ryjin --warm -n auto -m "not stress" -o addopts= --no-progress tests  # warm timed run
pytest -n auto -m "not stress" -o addopts= -q tests

# fastapi/fastapi
ryjin --cold -n auto -o addopts= --no-progress tests
RYJIN_BENCH_METRICS=1 ryjin --warm -n auto -o addopts= --no-progress tests  # priming run (untimed)
RYJIN_BENCH_METRICS=1 ryjin --warm -n auto -o addopts= --no-progress tests  # warm timed run
pytest -n auto --dist loadgroup -o addopts= -q tests
```
