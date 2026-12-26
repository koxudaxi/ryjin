# Comparison & Benchmarks

Every benchmark below compares `ryjin` and upstream `pytest` with the same worker count
(`-n auto`) and the same Python interpreter — no single-core comparisons. Results are reported
both with line coverage (`--cov`) and without coverage. Parity is verified first with
`scripts/diff_oracle.py` (`DIFFS = 0`).

## Environment & methodology

- **Hardware**: Apple M6 (12 cores, `-n auto` = 12 workers)
- **Python**: CPython `3.14.10` (`macOS-27.2.1-arm64`)
- **`ryjin`**: `0.3.0` (`target/release/ryjin`)
- **Upstream tooling**: `pytest-xdist 3.9.0`, `pytest-cov 7.1.0`, `coverage 7.18.0` (`pytest 9.2.0` on
  `packaging` and `click`; `pytest 9.1.1` on `fastapi`)
- **Coverage mode**: Line-only coverage (`--cov-config=/dev/null` passed to both `ryjin` and `pytest-cov`)
- **Cold runs**: `.ryjin_cache`, `.pytest_cache`, and `.coverage` are deleted before every cold run
- **Warm runs**: One priming run starts the persistent daemon, then three consecutive runs are timed
- **Metric**: Best of 3 wall-clock runs (seconds, lower is better)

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
| `pypa/packaging` | 4.38s | 10.87s | 16.97s | **2.5×** / 3.9× | **2.18s** | **5.0×** / 7.8× |
| `pallets/click` | 0.72s | 2.67s | 3.66s | **3.7×** / 5.1× | **0.44s** | **6.1×** / 8.3× |
| `fastapi/fastapi` | 8.38s | 12.15s | 14.38s | **1.5×** / 1.7× | **6.36s** | **1.9×** / 2.3× |

### Time breakdown: pure test execution vs. runner & coverage overhead

Each bar in the chart above splits total wall-clock time into two segments:

- **Pure test & fixture execution (light base)** — critical-path time spent inside test functions and
  fixture setup/call/teardown across 12 workers with coverage disabled (measured per worker with
  warm duration-weighted scheduling enabled).
- **Runner, collection & `--cov` overhead (solid)** — total wall-clock time minus pure test
  execution: interpreter startup, collection, worker dispatch/IPC, hook framing, coverage tracing,
  and report merging.

This highlights Amdahl's law across different test workloads. On matrix and CLI suites
(`packaging`, `click`), runner and coverage overhead accounts for **91–95%** of `pytest`'s total
wall-clock time. On `fastapi/fastapi`, the `6.02s` no-coverage pure-execution floor accounts for
**94.7%** of `ryjin`'s warm `--cov` runtime (`6.36s`) — FastAPI, Pydantic V2, Starlette ASGI, and
Trio test work dominates, while `ryjin` cuts the remaining runner and coverage overhead from
`6.13s` (`sysmon`) / `8.36s` (`ctrace`) down to **`0.34s`** (**18.0×** / **24.6×** smaller).

| Suite | Pure test & fixture execution (12-worker floor) | `ryjin --cov` (warm) overhead | `ryjin --cov` (cold) overhead | `pytest --cov` (`sysmon`) overhead | `pytest --cov` (`ctrace`) overhead | Warm overhead reduction (vs `sysmon` / `ctrace`) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `pypa/packaging` | 0.99s | **1.19s** | 3.39s | 9.88s | 15.98s | **8.3×** / 13.4× |
| `pallets/click` | 0.18s | **0.26s** | 0.54s | 2.49s | 3.48s | **9.6×** / 13.4× |
| `fastapi/fastapi` | 6.02s | **0.34s** | 2.36s | 6.13s | 8.36s | **18.0×** / 24.6× |

## Three-suite results without coverage (`-n auto`)

Best of 3 wall-clock runs measured on the same Apple M6 machine (`-n auto` = 12 workers,
CPython `3.14.10`, `-o addopts=`, no `--cov` flag). On `pallets/click`, `pytest` prints
`2,698 passed, 25 skipped, 2 xfailed`; `ryjin` combines `skipped` and `xfailed` as `27 skipped`.

| Suite | `ryjin` (cold) | `pytest -n auto` | Cold speedup | `ryjin` (warm) | Warm speedup |
| --- | ---: | ---: | ---: | ---: | ---: |
| `pypa/packaging` | 3.98s | 10.58s | **2.7×** | **1.87s** | **5.7×** |
| `pallets/click` | 0.69s | 2.46s | **3.6×** | **0.40s** | **6.2×** |
| `fastapi/fastapi` | 7.82s | 11.40s | **1.5×** | **6.21s** | **1.8×** |

## Runner feature & compatibility matrix

Observed versions tested on the same machine against `pallets/click` (`-m "not stress"`,
`2,698 passed, 27 skipped` baseline). Note that `rustest` (`Apex-Engineers-Inc/rustest`) is a
Python test runner, distinct from the Rust `rstest` crate.

| Capability | `ryjin 0.3.0` | `pytest + xdist + cov` | `rustest 1.1.4` | `pytest-rs 0.0.18` | `karva 0.0.1a14` |
| --- | --- | --- | --- | --- | --- |
| `pluggy` & third-party `pytest` plugins | Yes (passthrough fallback for unknown flags) | Yes (reference implementation) | Partial | Partial | No (standalone runner) |
| `pallets/click` (`-m "not stress"`) | `2,698 passed, 27 skipped` (`DIFFS = 0`) | `2,698 passed, 27 skipped` (reference) | `2,693 passed, 5 errors` (`test_shell_completion.py`, `test_utils/{test_KeepOpenFile,test_LazyFile}.py`) | `2,696 passed, 2 failed` (`test_light_imports`, `test_path_dash_no_byteswarning`) | `9 passed, 2 failed, 2 errors` (`No module named 'pytest'`) |
| Prebuilt Windows wheels | Yes | Yes | Yes | No | Yes |
| Built-in line coverage (`--cov` / `--diff-cov`) | Yes (`sys.monitoring`) | Via `pytest-cov` | No | No | No |
| Incremental `--affected` & early cutoff | Yes | Via `pytest-testmon` | No | No | No |
| Live `--probe`, `--expect-red`, & `watch --dap` | Yes | No | No | No | No |

## Reproduce the parity check & timings

For warm timings, run one untimed priming command first to start and populate the persistent
daemon, then time three consecutive runs and take the best wall-clock time. Note that
`scripts/diff_oracle.py` is run without `--cov` (matching `.github/workflows/conformance.yml`) to
verify exit-code and per-nodeid JUnit XML outcome parity (`DIFFS = 0`), because
`--cov --cov-config=/dev/null` compares raw `coverage.py` JSON line sets where `ryjin` additionally
traces pre-collection imports and excludes `if TYPE_CHECKING:` blocks by default.

```bash
# pypa/packaging (with coverage)
python3 scripts/diff_oracle.py --ryjin target/release/ryjin --repo /path/to/packaging -n 12 --ignore=tests/property --ignore-addopts tests
ryjin --cold -n auto --cov=packaging --cov-config=/dev/null --ignore=tests/property -o addopts= --no-progress tests
ryjin --warm -n auto --cov=packaging --cov-config=/dev/null --ignore=tests/property -o addopts= --no-progress tests  # priming run (untimed)
ryjin --warm -n auto --cov=packaging --cov-config=/dev/null --ignore=tests/property -o addopts= --no-progress tests  # warm timed run
COVERAGE_CORE=sysmon pytest -n auto --cov=packaging --cov-config=/dev/null --ignore=tests/property -o addopts= -q tests
COVERAGE_CORE=ctrace pytest -n auto --cov=packaging --cov-config=/dev/null --ignore=tests/property -o addopts= -q tests

# pallets/click (with coverage)
python3 scripts/diff_oracle.py --ryjin target/release/ryjin --repo /path/to/click -n 12 -m "not stress" --ignore-addopts tests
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
ryjin --warm -n auto --ignore=tests/property -o addopts= --no-progress tests  # priming run (untimed)
ryjin --warm -n auto --ignore=tests/property -o addopts= --no-progress tests  # warm timed run
pytest -n auto --ignore=tests/property -o addopts= -q tests

# pallets/click
ryjin --cold -n auto -m "not stress" -o addopts= --no-progress tests
ryjin --warm -n auto -m "not stress" -o addopts= --no-progress tests  # priming run (untimed)
ryjin --warm -n auto -m "not stress" -o addopts= --no-progress tests  # warm timed run
pytest -n auto -m "not stress" -o addopts= -q tests

# fastapi/fastapi
ryjin --cold -n auto -o addopts= --no-progress tests
ryjin --warm -n auto -o addopts= --no-progress tests  # priming run (untimed)
ryjin --warm -n auto -o addopts= --no-progress tests  # warm timed run
pytest -n auto --dist loadgroup -o addopts= -q tests
```
