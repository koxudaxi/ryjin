"""Differential Parity Oracle: verifies `ryjin` matches upstream `pytest` with `DIFFS = 0`.

Coding agents MUST run this gate after any modification to `crates/ryjin/` or `zygote_host.py`:
    python3 scripts/diff_oracle.py --ryjin target/release/ryjin --repo /path/to/repo --python /path/to/python
"""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
import time
from pathlib import Path


def parse_pytest_summary(output: str) -> dict[str, int] | None:
    counts = {"passed": 0, "failed": 0, "skipped": 0, "xfailed": 0, "xpassed": 0, "errors": 0}
    found = False
    for line in reversed([ln.strip() for ln in output.splitlines() if ln.strip()]):
        if " in " in line and any(
            k in line
            for k in ("passed", "failed", "skipped", "error", "xfailed", "xpassed", "no tests ran")
        ):
            found = True
            for key in ("passed", "failed", "skipped", "xfailed", "xpassed", "error", "errors"):
                m = re.search(r"(\d+)\s+" + key + r"\b", line)
                if m:
                    norm = "errors" if key in ("error", "errors") else key
                    counts[norm] = int(m.group(1))
            break
    return counts if found else None


def parse_ryjin_summary(output: str) -> dict[str, object] | None:
    for line in reversed(output.splitlines()):
        try:
            obj = json.loads(line)
            if obj.get("t") == "summary":
                return obj
        except Exception:
            continue
    return None


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--ryjin", type=Path, required=True, help="Path to compiled `ryjin` binary")
    ap.add_argument("--repo", type=Path, required=True, help="Target Python repository root")
    ap.add_argument("--python", default=sys.executable, help="Target Python interpreter")
    ap.add_argument("-n", "--workers", type=int, default=2, help="Worker count")
    ap.add_argument("-m", "--markexpr", default=None, help="Optional pytest marker expression")
    ap.add_argument("--ignore", action="append", default=[], help="Paths to ignore")
    ap.add_argument("targets", nargs="*", help="Optional test paths")
    args = ap.parse_args()

    repo = args.repo.resolve()
    ryjin = args.ryjin.resolve()
    env = os.environ.copy()
    src_dir = repo / "src"
    pypath = str(src_dir if src_dir.is_dir() else repo)
    env["PYTHONPATH"] = pypath + (f":{env['PYTHONPATH']}" if "PYTHONPATH" in env else "")

    ig_flags = [f"--ignore={p}" for p in args.ignore]
    mark_flags = ["-m", args.markexpr] if args.markexpr else []

    t0 = time.perf_counter()
    py_res = subprocess.run(
        [args.python, "-m", "pytest", "-q", "-o", "addopts=", *mark_flags, *ig_flags, *args.targets],
        cwd=repo,
        env=env,
        stdin=subprocess.DEVNULL,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
    )
    py_ms = (time.perf_counter() - t0) * 1000.0
    if py_res.returncode not in (0, 1, 5):
        print(
            f"FAIL: pytest exited with unexpected status {py_res.returncode}:\n{py_res.stdout}\n{py_res.stderr}",
            file=sys.stderr,
        )
        return 2
    py_counts = parse_pytest_summary(py_res.stdout + "\n" + py_res.stderr)
    if py_counts is None:
        print(
            f"FAIL: pytest produced no parseable summary:\n{py_res.stdout}\n{py_res.stderr}",
            file=sys.stderr,
        )
        return 2

    t1 = time.perf_counter()
    ry_res = subprocess.run(
        [
            str(ryjin),
            "--root",
            str(repo),
            "run",
            "-n",
            str(args.workers),
            "--cov",
            "--cold",
            "--llm",
            "--python",
            args.python,
            "--cov-config=/dev/null",
            "-o",
            "addopts=",
            *mark_flags,
            *ig_flags,
            *args.targets,
        ],
        cwd=repo,
        env=env,
        stdin=subprocess.DEVNULL,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
    )
    ry_ms = (time.perf_counter() - t1) * 1000.0
    if ry_res.returncode not in (0, 1, 5):
        print(
            f"FAIL: ryjin exited with unexpected status {ry_res.returncode}:\n{ry_res.stdout}\n{ry_res.stderr}",
            file=sys.stderr,
        )
        return 2
    ry_sum = parse_ryjin_summary(ry_res.stdout)
    if ry_sum is None:
        print(f"FAIL: ryjin produced no summary JSONL:\n{ry_res.stdout}\n{ry_res.stderr}", file=sys.stderr)
        return 2
    if (py_res.returncode == 0) != (ry_res.returncode == 0):
        print(
            f"PARITY FAILURE: exit code mismatch pytest={py_res.returncode} ryjin={ry_res.returncode}",
            file=sys.stderr,
        )
        return 1

    diffs: dict[str, tuple[int, int]] = {}
    py_pass = py_counts["passed"]
    py_fail = py_counts["failed"] + py_counts["errors"]
    py_skip = py_counts["skipped"] + py_counts["xfailed"] + py_counts["xpassed"]

    ry_pass = int(ry_sum.get("passed", 0))
    ry_fail = int(ry_sum.get("failed", 0))
    ry_skip = int(ry_sum.get("skipped", 0))

    if py_pass != ry_pass:
        diffs["passed"] = (py_pass, ry_pass)
    if py_fail != ry_fail:
        diffs["failed"] = (py_fail, ry_fail)
    if py_skip != ry_skip:
        diffs["skipped"] = (py_skip, ry_skip)

    print(
        json.dumps(
            {
                "repo": repo.name,
                "pytest_serial_ms": round(py_ms, 1),
                "ryjin_cold_cov_ms": round(ry_ms, 1),
                "backend": ry_sum.get("backend"),
                "cov_lines_hit": ry_sum.get("cov_lines_hit"),
                "pytest": {"passed": py_pass, "failed": py_fail, "skipped": py_skip},
                "ryjin": {"passed": ry_pass, "failed": ry_fail, "skipped": ry_skip},
                "diffs": diffs,
            },
            indent=2,
        )
    )
    if diffs:
        print(f"PARITY FAILURE: DIFFS = {len(diffs)} -> {diffs}", file=sys.stderr)
        return 1
    print("PARITY OK: DIFFS = 0")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
