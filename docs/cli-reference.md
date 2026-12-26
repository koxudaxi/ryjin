# CLI Reference

Exit codes: `0` all executed tests passed (or semantic early cutoff / zero matching tests), `1` one
or more tests failed, timed out, or failed a runtime check (`ryjin attach`), `2` configuration,
argument, missing interpreter/feature, `--cov-fail-under`, or `--diff-cov-fail-under` failure.

When the first argument after optional `--root <DIR>` is not a known subcommand (`collect`,
`affected`, `daemon`, `doctor`, `init`, `plan`, `watch`, `dev`, `attach`, `run`, `help`) and not
`--version` / `--help`, ryjin routes directly to `ryjin run`.

## Global options

| Option | Meaning |
| --- | --- |
| `--root <PATH>` | Project root directory (defaults to the current working directory) |
| `-V`, `--version` | Print the ryjin version (`ryjin 0.3.0`) |
| `-h`, `--help` | Print top-level or subcommand help |

## `ryjin run`

Execute pytest and unittest suites (also the default when `run` is omitted).

```text
Usage: ryjin [OPTIONS] [PATHS]...
       ryjin run [OPTIONS] [PATHS]...
```

| Option | Meaning |
| --- | --- |
| `-k`, `--keyword <EXPR>` | Filter tests by keyword expression (3-valued static filter) |
| `-m`, `--markexpr <EXPR>` | Filter tests by marker expression (3-valued static filter) |
| `-x`, `--exitfirst` | Exit immediately on the first failure or error (equivalent to `--maxfail=1`) |
| `--maxfail <N>` | Stop test execution after `N` failures or errors |
| `--lf`, `--last-failed` | Re-run only tests recorded in `.pytest_cache/v/cache/lastfailed` |
| `--ff`, `--failed-first` | Run previously failed tests first, then the remaining tests |
| `--lfnf`, `--last-failed-no-failures <MODE>` | Behavior when `--lf` finds no recorded failures: `all` or `none` |
| `--cache-clear` | Clear `.pytest_cache` entries before executing tests |
| `-n`, `--workers`, `--numprocesses <N\|auto>` | Parallel worker count (`auto` / `logical` resolves CPU count; default: `auto`) |
| `--progress <MODE>` | Live pytest-style progress output: `auto`, `always`, or `never` (default: `auto`; always disabled under `--llm`) |
| `--no-progress` | Disable live progress output (shortcut for `--progress=never`) |
| `-q`, `--quiet` | Suppress the `collected N items` progress header |
| `--backend <MODE>` | Execution backend: `auto`, `subinterp`, `fork`, or `spawn` |
| `--subinterp` | Shortcut for `--backend subinterp` |
| `--cold` | Skip starting or reusing the persistent warm daemon |
| `--warm` | Enable the warm daemon even in CI environments |
| `--daemon-ttl <SEC>` | Override the warm daemon idle timeout in seconds |
| `--require-tests` | Exit non-zero when zero tests are collected or executed (prevents silent empty runs) |
| `--no-fast-asgi` | Disable the fast ASGI direct execution path and run ASGI tests through the standard `pytest` protocol |
| `--no-subproc-zygote` | Disable the POSIX Python subprocess fork-server and spawn child Python processes directly |
| `--replay-cache` | Replay unchanged hermetic test-file capsules using semantic AST fingerprints and line/arc remapping |
| `--affected [REF\|PATH...]` | Run only tests affected by changed files or a Git revision (defaults to working tree/staged/untracked changes when omitted; falls back to full suite on config, root `conftest.py`, deleted `.py`, or test-data edits) |
| `--snapshot-update` | Record and atomically update built-in `ryjin.snapshot()` expectations via `heki_ast` (and forward to `syrupy` when installed) |
| `--snapshot-warn-unused` | Forward unused-snapshot warnings to `syrupy` (single worker when active) |
| `--snapshot-details` | Forward detailed snapshot diff output to `syrupy` |
| `--inline-snapshot <MODE>` | Forward third-party `inline-snapshot` mode (`create`/`fix`/`update` keep file affinity and serialize write-back; `review` forwards to single-process `pytest`) |
| `--junitxml`, `--junit-xml <PATH>` | Write a single supervisor-aggregated `xunit2` JUnit XML report atomically (supports `-o junit_suite_name=...`) |
| `--ctrf <PATH>` | Write a single supervisor-aggregated CTRF JSON report atomically |
| `--reruns <N>` | Retry failed/error tests up to `N` times with fixture teardown and re-setup |
| `--reruns-delay <SEC>` | Delay in seconds between retry attempts (default: `0`) |
| `--only-rerun <REGEX>` | Retry only failures matching at least one regex (repeatable) |
| `--cov[=SRC]` | Enable `sys.monitoring` line coverage (optionally restricting source path) |
| `--no-cov` | Disable coverage and clear `--cov-report` / `--cov-fail-under` |
| `--cov-branch` | Enable branch coverage measurement and reporting |
| `--cov-config <PATH>` | Read coverage configuration defaults from `PATH` |
| `--cov-append` | Merge coverage hits with previously recorded `.ryjin_cache` coverage data |
| `--no-cov-on-fail` | Skip coverage reports and threshold checks when tests fail |
| `--cov-report <SPEC>` | Coverage report format: `term`, `term-missing`, `xml[:PATH]`, `lcov[:PATH]`, `json[:PATH]` |
| `--cov-fail-under <PCT>` | Exit `2` when total coverage percentage is below `PCT` |
| `--diff-cov [REF]` | Compute coverage of changed executable lines from `git diff -U0` (defaults to `HEAD` plus untracked `.py` files, or default branch merge-base when clean) |
| `--diff-cov-fail-under <PCT>` | Exit `2` when diff coverage percentage is below `PCT` (implies `--cov` and `--diff-cov`) |
| `--durations <N>` | Show the `N` slowest `setup` / `call` / `teardown` durations (`0` shows all above `--durations-min`) |
| `--durations-min <SEC>` | Minimal duration in seconds for `--durations` output (default: `0.005`) |
| `--timeout <SEC>` | Hard wall-clock execution timeout in seconds |
| `--shard <M/N>` | Run 1-indexed shard `M` of `N` using fixture-scope grouping and duration-weighted sharding |
| `--splits <N>` `--group <M>` | `pytest-split` compatible alias for `--shard M/N` |
| `--randomly-seed <SEED>` | Deterministic shuffle (integer seed, `last`, or `default`) preserving stateful module order |
| `--dist <MODE>` | Distribution hint: `load`, `loadscope`, `loadfile`, `loadgroup`, `worksteal`, or `no` |
| `--llm` | Compact JSONL output with first-party frame elision, failure diagnostics (`stage`, `exc_type`, `hit_project_code`), and secret redaction |
| `--llm-full-tb` | Enable `--llm` with full unelided tracebacks |
| `--expect-red` | Validate a failing TDD test: exit `0` only on `valid_red` (`stage == "call"` and `hit_project_code == true`, excluding syntax/import/fixture errors); exit `1` on `unexpected_green` or `bad_red` |
| `--locals` | Capture redacted failure frame locals with zero re-execution |
| `--probe <TARGET>` | One-shot `sys.monitoring` probe (`module:qualname` or `file.py:line`) |
| `--vars <CSV>` | Limit `--probe` locals to comma-separated variable names |
| `--max-hits <N>` | Maximum `--probe` hits per target (default: `1`) |
| `--ignore <PATH>` | Ignore path during collection |
| `--ignore-glob <GLOB>` | Ignore paths matching glob pattern during collection (repeatable) |
| `--deselect <NODEID>` | Deselect tests matching a nodeid prefix during collection (repeatable) |
| `--basetemp <DIR>` | Root temporary directory for pytest `tmp_path` fixtures |
| `-c`, `--config-file <PATH>` | Load pytest configuration from `PATH` |
| `--import-mode <MODE>` | Module import mode: `prepend`, `append`, or `importlib` |
| `--disable-warnings` | Disable warning summaries and warning reporting |
| `-o`, `--override-ini <K=V>` | Override a pytest ini option (forwarded to every worker) |
| `-W`, `--pythonwarnings <FILT>` | Add a Python warning filter (forwarded to every worker) |
| `--benchmark-disable` / `--benchmark-skip` / `--benchmark-only` | Control the built-in zero-overhead `benchmark` fixture |
| `--python <PATH>` | Explicit Python interpreter path (symlinks preserved) |

### Transparent pytest passthrough

Passing `--pdb`, `--trace`, `-s`, `--capture=*`, `--doctest-*`, `--collect-only` / `--co`, `--nf`,
`--sw`, `--fixtures`, `--markers`, `--setup-*`, `--inline-snapshot=review`, `-p`, IDE runner
scripts (`vscode_pytest`, `_jb_pytest_runner.py`), or any unknown third-party flag forwards the
command directly to single-process `pytest`.

## `ryjin collect`

Zero-import parallel static AST test and fixture discovery.

```text
Usage: ryjin collect [OPTIONS] [PATHS]...
```

| Option | Meaning |
| --- | --- |
| `-k`, `--keyword <EXPR>` | Filter discovered tests by keyword expression |
| `--json` | Emit summary (and test entries when combined with `--list`) as JSON |
| `--list` | List individual test node IDs, static case counts, and isolation modes |

## `ryjin affected`

Compute affected test files from modified Python modules.

```text
Usage: ryjin affected --changed <PATH>... [--json]
```

| Option | Meaning |
| --- | --- |
| `--changed <PATH>...` | One or more changed Python files (required) |
| `--json` | Emit structured JSON including graph metrics and dynamic edges used |

## `ryjin daemon`

Manage persistent pre-warmed execution daemons across repositories and parallel `git worktree`
checkouts.

```text
Usage: ryjin daemon <start|stop|status|list> [--python <PATH>] [--all]
```

| Action / flag | Meaning |
| --- | --- |
| `start` | Start or verify the warm daemon for the current repository and interpreter |
| `stop` | Stop the warm daemon for the current repository (pass `--all` to stop every active daemon) |
| `status` | Report whether the warm daemon for the current repository is running |
| `list` | List all active warm daemons across repositories and `git worktree` checkouts |

Set `RYJIN_DAEMON_TRANSPORT=tcp` to force authenticated loopback TCP instead of Unix Domain Sockets
on POSIX platforms. Windows always uses authenticated loopback TCP.

## `ryjin doctor`

Run static AST diagnostics for global mutations, OS-process mutations, single-phase C-extensions,
fixed-port session fixtures, and zero-assert test files. In `--json` mode, reports
`recommended_backend` (`"subinterp"` or `"fork"`). Pass `--compat` to audit installed `pytest`
plugins, hooks, and configuration items for execution compatibility.

```text
Usage: ryjin doctor [--json] [--compat]
```

## `ryjin init`

Initialize starter `ryjin` configuration and coding-agent workflow instructions (such as
`AGENTS.md` TDD snippets) for a repository.

```text
Usage: ryjin init [OPTIONS]
```

## `ryjin plan`

Preview execution `backend`, 3-valued static `-k`/`-m` pruning counts, and duration-weighted
shard assignments without executing tests.

```text
Usage: ryjin plan [--json] [RUN_OPTIONS...]
```

## `ryjin watch`

Watch Python files and re-run affected tests with debounced semantic early cutoff and optional DAP
server mode.

```text
Usage: ryjin watch [OPTIONS] [PATHS]...
```

| Option | Meaning |
| --- | --- |
| `-k`, `--keyword <EXPR>` | Filter tests by keyword expression |
| `-m`, `--markexpr <EXPR>` | Filter tests by marker expression |
| `-n`, `--workers <N>` | Worker count (default: `2`) |
| `--cov` | Enable line coverage |
| `--llm` | Emit compact JSONL events |
| `--locals` | Capture redacted failure locals |
| `--python <PATH>` | Explicit Python interpreter path |
| `--dap [HOST:PORT]` | Start embedded DAP server (defaults to `127.0.0.1:5678`) |
| `--break-on-fail` | Break into DAP on test failures |
| `--debounce-ms <MS>` | Debounce window in milliseconds (default: `80`) |
| `--max-cycles <N>` | Stop after `N` watch cycles |

## `ryjin dev`

Supervise an application command alongside background affected testing and prepare an authenticated
loopback attach endpoint.

```text
Usage: ryjin dev --cmd <COMMAND> [OPTIONS]
```

| Option | Meaning |
| --- | --- |
| `--cmd <COMMAND>` | Shell command to run and supervise |
| `-n`, `--workers <N>` | Worker count for background tests (default: `2`) |
| `--llm` | Emit compact JSONL events |
| `--python <PATH>` | Explicit Python interpreter path |
| `--debounce-ms <MS>` | Debounce window in milliseconds (default: `80`) |
| `--max-cycles <N>` | Stop after `N` test cycles |

## `ryjin attach`

Attach a one-shot live probe to a running Python 3.14+ process (`PEP 768` `sys.remote_exec`), with
authenticated `ryjin dev` loopback fallback when OS policy denies task-port access.

```text
Usage: ryjin attach <PID> [OPTIONS]
```

| Option | Meaning |
| --- | --- |
| `--probe <TARGET>` | Target `module:qualname` or `file.py:line` (defaults to stack + asyncio task dump when omitted) |
| `--vars <CSV>` | Comma-separated local variable names to capture |
| `--max-hits <N>` | Maximum probe hits (default: `1`) |
| `--timeout <SEC>` | Wait timeout in seconds (default: `5.0`) |
| `--python <PATH>` | Explicit Python 3.14+ interpreter path |
