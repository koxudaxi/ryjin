# Debugging & Live Probing

ryjin combines zero-re-execution failure locals, targeted `sys.monitoring` probes, an embedded
Debug Adapter Protocol (DAP) server, and live process attachment (`PEP 768`) without changing your
source code.

## Disjoint `sys.monitoring` tool slots

All monitoring features operate on strictly disjoint `sys.monitoring` tool slots so they never
interfere with one another:

| Feature | `sys.monitoring` slot |
| --- | --- |
| `--dap` (interactive debugger) | `DEBUGGER_ID = 0` |
| `--probe` and `ryjin attach` | `PROBE_TOOL_ID = 3` |
| `--cov` (line coverage) | `COVERAGE_TOOL_ID = 4` |

For `--probe` and `--dap`, ryjin registers `set_local_events` only on the target `CodeType` objects
and returns `sys.monitoring.DISABLE` once a probe reaches `--max-hits`, keeping non-target code at
native execution speed.

## Failure frame locals (`--locals`)

Capture local variables at the failing frame during the initial run with no re-execution:

```console
$ ryjin --locals tests/test_billing.py
$ ryjin --llm --locals tests/test_billing.py
```

Both human-readable and `--llm` JSONL outputs redact secret-looking names and cap container depth
and string length.

## One-shot probes (`--probe`)

Inspect a function entry or exact source line during a test run without editing the file:

```console
# Function probe
$ ryjin --probe pkg.billing:calculate_tax --vars subtotal,region tests/test_billing.py

# Line probe
$ ryjin --probe src/pkg/billing.py:42 --max-hits 3 --llm tests/test_billing.py
```

| Flag | Meaning |
| --- | --- |
| `--probe <TARGET>` | `module:qualname` for function entry or `file.py:line` for a specific line (repeatable) |
| `--vars <CSV>` | Comma-separated local variable names to capture |
| `--max-hits <N>` | Stop capturing and disable monitoring after `N` hits per target (default: `1`) |

## Watch mode and embedded DAP (`ryjin watch`)

Watch Python files for edits, apply semantic early cutoff, and re-run only affected tests:

```console
$ ryjin watch --llm --locals
$ ryjin watch --dap --break-on-fail
$ ryjin watch --dap 127.0.0.1:5678 --break-on-fail tests/test_billing.py
```

When `--dap` is passed without an address, ryjin listens on `127.0.0.1:5678`. Combine it with
`--break-on-fail` to pause on test failures in any DAP-compatible editor.

## App supervisor (`ryjin dev`)

Run your application command in the foreground while ryjin supervises background affected tests on
file changes:

```console
$ ryjin dev --cmd "python -m myapp.server" --llm
```

`ryjin dev` also prepares an authenticated loopback attach endpoint (`127.0.0.1` with a random
token and `0600` metadata file) so `ryjin attach` can inspect the running app even when OS security
policy denies `task_for_pid`.

## Live process attachment (`ryjin attach`)

Attach a one-shot probe to a running Python 3.14+ process via `PEP 768` (`sys.remote_exec`):

```console
# Capture live thread stacks and running asyncio tasks
$ ryjin attach 12345

# Probe a specific function or line
$ ryjin attach 12345 --probe myapp.views:handle_request --vars user_id --max-hits 1 --timeout 5
```

If OS policy denies task-port access (for example on macOS without elevated entitlements), ryjin
automatically checks for the authenticated loopback endpoint created by `ryjin dev`. If neither
channel is available, it exits with `2` and explains how to start the process under `ryjin dev`.

!!! note "Python version requirement"

    `ryjin attach` requires Python 3.14 or newer because `sys.remote_exec` (`PEP 768`) was
    introduced in Python 3.14. Older interpreters exit with code `2`.
