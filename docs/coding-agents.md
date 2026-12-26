# Coding Agents

ryjin gives coding agents concise, structured feedback on the first test run so they do not waste
turns adding temporary `print` statements, re-running entire suites, or parsing verbose terminal
tracebacks.

## Compact JSONL output with `--llm`

Pass `--llm` to emit one JSON object per line instead of formatted prose:

```console
$ ryjin --affected --llm --locals
```

Event types:

| `t` field | Purpose | Key fields |
| --- | --- | --- |
| `probe` | Captured `sys.monitoring` probe hit | `at`, `fn`, `stack`, `locals` |
| `fail` | Failing test case | `id`, `stage` (`collect` / `setup` / `call` / `teardown`), `exc_type`, `hit_project_code`, `msg`, `locals` (with `--locals`), `reruns` |
| `summary` | Run outcome and timings | `backend`, `passed`, `failed`, `skipped`, `red_status` (`valid_red` / `unexpected_green` / `bad_red`), `red_hint`, `cov_lines_hit`, `cov_pct`, `diff_cov_pct`, `diff_cov_lines`, `diff_cov_missing`, `durations`, `wall_ms`, `early_cutoff`, `timed_out`, `cov_fail_under_failed`, `diff_cov_fail_under_failed` |

In `--llm` mode, tracebacks elide third-party frames to focus on first-party code. Pass
`--llm-full-tb` when you need complete unelided tracebacks.

### Validating TDD failures with `--expect-red`

Before writing implementation code, pass `--expect-red` so ryjin verifies mechanically that your new
failing test fails for the right reason:

```console
$ ryjin tests/test_orders.py::test_rejects_negative_qty --expect-red --llm --locals
```

- **`valid_red` (exit `0`)**: at least one target test executed, zero selected tests passed, every
  failure occurred in `"stage": "call"`, reached first-party non-test project code
  (`"hit_project_code": true`), and was not a `SyntaxError`, `IndentationError`, `TabError`,
  `ImportError`, `ModuleNotFoundError`, `FixtureLookupError`, or `CollectError`. The failing node ID
  is saved to `lastfailed` so `ryjin --lf --llm` immediately verifies the Green step.
- **`unexpected_green` (exit `1`)**: target tests passed instead of reproducing the missing behavior.
- **`bad_red` (exit `1`)**: a test failed during `collect` / `setup` / `teardown`, raised an
  import/syntax/fixture error, executed zero tests, or never reached project code
  (`"hit_project_code": false`). Fix the test before editing implementation code.

### Locals and secret redaction

With `--locals`, ryjin captures frame locals directly during failure handling with zero test
re-execution. Values are bounded in depth and length, and sensitive variable or mapping keys
matching secret patterns (such as tokens, secrets, passwords, API keys, credentials, and bearer
headers) are replaced with `[REDACTED]`.

## Official Red-Green agent snippet (`AGENTS.md` / `SKILL.md`)

Paste this snippet directly into `AGENTS.md` or a TDD skill for Claude Code, Codex, Antigravity, or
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

See [Debugging & Live Probing](debugging.md) for `--probe`, `ryjin watch --dap`, `ryjin dev`, and
`ryjin attach`.

## Bootstrapping, verification guards, and parallel `git worktree` daemons

Use these CLI helpers when running coding agents across repositories or concurrent `git worktree`
checkouts:

- **`ryjin init`**: generate starter `ryjin` configuration and `AGENTS.md` TDD instructions for a
  repository.
- **`ryjin doctor --compat`**: audit `pytest` plugins, hooks, and config options before delegating
  automated runs.
- **`--require-tests`**: pass on targeted agent runs (`ryjin tests/test_orders.py --require-tests --llm`)
  to fail instead of exiting `0` when zero tests match a path, `-k`, or `-m` expression.
- **`--no-fast-asgi`**: disable the fast ASGI direct execution path when diagnosing ASGI plugin or
  lifespan interactions.
- **`ryjin daemon list` / `ryjin daemon stop --all`**: inspect active warm daemons across parallel
  `git worktree` checkouts and shut them all down cleanly after agent sessions finish.

## Pydantic AI V2 (`RyjinCapability`)

[Pydantic AI](https://ai.pydantic.dev/) (`pydantic-ai`) is a type-safe Python agent framework for
building tool-using LLM applications. Its capability interface lets reusable toolsets plug straight
into an `Agent`.

The ryjin wheel bundles `ryjin.pydantic_ai.RyjinCapability` with zero required dependencies
(`pydantic-ai` is optional—install it only if you use this integration). It adds:

- `ryjin_test(paths=None, keyword=None, affected=False, include_locals=True, expect_red=False, last_failed=False)`:
  runs `ryjin --llm` and returns parsed JSONL events.
- `ryjin_probe`: runs targeted `--probe` captures without editing source files.
- A post-edit `after_tool_execute` hook that tracks edited `.py` files and runs `--affected`.
- Built-in instructions enforcing the Red (`expect_red=True`) -> Green (`last_failed=True` /
  `ryjin_probe`) -> Verify (`affected=True`) workflow without temporary `print` statements.

```python
from pydantic_ai import Agent
from ryjin.pydantic_ai import RyjinCapability

agent = Agent("anthropic:claude-sonnet-4-5", capabilities=[RyjinCapability()])
```
