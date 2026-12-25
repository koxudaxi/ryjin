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
| `fail` | Failing test case | `id`, `msg`, `locals` (with `--locals`) |
| `summary` | Run outcome and timings | `backend`, `passed`, `failed`, `skipped`, `cov_lines_hit`, `cov_pct`, `wall_ms`, `early_cutoff`, `timed_out`, `cov_fail_under_failed` |

In `--llm` mode, tracebacks elide third-party frames to focus on first-party code. Pass
`--llm-full-tb` when you need complete unelided tracebacks.

### Locals and secret redaction

With `--locals`, ryjin captures frame locals directly during failure handling with zero test
re-execution. Values are bounded in depth and length, and sensitive variable or mapping keys
matching secret patterns (such as tokens, secrets, passwords, API keys, credentials, and bearer
headers) are replaced with `[REDACTED]`.

## Recommended agent workflow

1. Run targeted affected tests after edits:

    ```console
    $ ryjin --affected --llm --locals
    ```

2. When a failure needs state from an inner function that did not raise directly, attach a one-shot
   probe without editing any source file:

    ```console
    $ ryjin --llm --probe pkg.orders:apply_discount --vars price,coupon_rate tests/test_orders.py
    ```

3. Use `ryjin doctor --json` or `ryjin plan --json` when inspecting repository compatibility or
   shard layout programmatically.

4. Before finishing, run the relevant suite or full cold verification if requested by the project:

    ```console
    $ ryjin --cold -n auto --llm
    ```

See [Debugging & Live Probing](debugging.md) for `--probe`, `ryjin watch --dap`, `ryjin dev`, and
`ryjin attach`.

## Pydantic AI V2 (`RyjinCapability`)

The ryjin wheel bundles `ryjin.pydantic_ai.RyjinCapability` with zero required dependencies
(`pydantic-ai` is an optional dependency you install only when using this integration). It adds:

- `ryjin_test`: runs `ryjin` with `--llm --locals` and returns structured output.
- `ryjin_probe`: runs targeted `--probe` captures without editing source files.
- A post-edit `after_tool_execute` hook that tracks edited files for fast feedback.
- Built-in instructions encouraging agents to use `--locals` and `--probe` instead of inserting
  temporary `print` statements.

```python
from pydantic_ai import Agent
from ryjin.pydantic_ai import RyjinCapability

agent = Agent("anthropic:claude-sonnet-4-5", capabilities=[RyjinCapability()])
```

## Using ryjin inside `AGENTS.md`

Add a short instruction block to your project's `AGENTS.md` so coding agents prefer ryjin's
structured feedback loop:

```markdown
## Testing

- Run affected tests with `ryjin --affected --llm --locals` after edits.
- Prefer `ryjin --probe module:qualname --vars a,b --llm` over temporary `print` debugging.
- Run `ryjin --cold -n auto --cov` before finalizing cross-cutting changes.
```
