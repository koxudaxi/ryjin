"""Differential Parity Oracle: verifies `ryjin` matches upstream `pytest` with `DIFFS = 0`.

Checks exit codes, aggregate summary counts, per-nodeid outcomes parsed from JUnit XML
(`passed`, `failed`, `error`, `skipped`, `xfailed`, `xpassed`), cold + consecutive warm runs,
and optional per-file coverage line sets against `coverage.py` JSON output.

Usage:
    python3 scripts/diff_oracle.py --ryjin target/release/ryjin --repo /path/to/repo --python /path/to/python
"""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
import tempfile
import time
import xml.etree.ElementTree as ET
from pathlib import Path

OUTCOME_SEVERITY: dict[str, int] = {
    "passed": 0,
    "skipped": 1,
    "xfailed": 2,
    "xpassed": 3,
    "failed": 4,
    "error": 5,
}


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


def _local_tag(tag: str) -> str:
    if "}" in tag:
        return tag.split("}", 1)[1]
    return tag


def _classify_testcase(case: ET.Element) -> str:
    best = "passed"
    for child in case:
        tag = _local_tag(child.tag)
        if tag == "error":
            outcome = "error"
        elif tag == "failure":
            outcome = "failed"
        elif tag == "skipped":
            skip_type = (child.attrib.get("type") or "").strip().lower()
            message = (child.attrib.get("message") or "").strip().lower()
            if skip_type == "pytest.xfail" or message.startswith("[xfail]"):
                outcome = "xfailed"
            elif skip_type == "pytest.xpass" or message.startswith("[xpass]"):
                outcome = "xpassed"
            else:
                outcome = "skipped"
        else:
            continue
        if OUTCOME_SEVERITY[outcome] > OUTCOME_SEVERITY[best]:
            best = outcome
    return best


def _testcase_nodeid(case: ET.Element) -> str:
    classname = (case.attrib.get("classname") or "").strip()
    name = (case.attrib.get("name") or "").strip()
    file_attr = (case.attrib.get("file") or "").strip().replace("\\", "/")
    if classname and name:
        return f"{classname}::{name}"
    if file_attr and name:
        return f"{file_attr}::{name}"
    return name or classname or file_attr


def parse_junit_xml(path: Path) -> dict[str, str]:
    """Parse JUnit XML into a mapping of normalized nodeid -> outcome."""
    tree = ET.parse(path)
    root = tree.getroot()
    outcomes: dict[str, str] = {}
    for elem in root.iter():
        if _local_tag(elem.tag) != "testcase":
            continue
        nodeid = _testcase_nodeid(elem)
        outcome = _classify_testcase(elem)
        prev = outcomes.get(nodeid)
        if prev is None or OUTCOME_SEVERITY[outcome] > OUTCOME_SEVERITY[prev]:
            outcomes[nodeid] = outcome
    return outcomes


def diff_nodeid_outcomes(
    expected: dict[str, str],
    actual: dict[str, str],
) -> dict[str, object]:
    """Compare per-nodeid outcomes between reference and candidate JUnit XML maps."""
    expected_keys = set(expected)
    actual_keys = set(actual)
    only_in_pytest = sorted(expected_keys - actual_keys)
    only_in_ryjin = sorted(actual_keys - expected_keys)
    mismatched: dict[str, dict[str, str]] = {}
    for nodeid in sorted(expected_keys & actual_keys):
        if expected[nodeid] != actual[nodeid]:
            mismatched[nodeid] = {"pytest": expected[nodeid], "ryjin": actual[nodeid]}
    diffs: dict[str, object] = {}
    if only_in_pytest:
        diffs["only_in_pytest"] = only_in_pytest
    if only_in_ryjin:
        diffs["only_in_ryjin"] = only_in_ryjin
    if mismatched:
        diffs["mismatched"] = mismatched
    return diffs


def _normalize_cov_path(raw_path: str, repo: Path | None) -> str:
    norm = raw_path.replace("\\", "/")
    if repo is not None:
        raw = Path(raw_path)
        if raw.is_absolute():
            for base in (repo, repo.resolve()):
                try:
                    return raw.relative_to(base).as_posix()
                except ValueError:
                    pass
    while norm.startswith("./"):
        norm = norm[2:]
    return norm


def parse_coverage_json(path: Path, repo: Path | None = None) -> dict[str, dict[str, set[int]]]:
    """Parse coverage.py / ryjin JSON report into per-file executed and executable line sets."""
    data = json.loads(path.read_text(encoding="utf-8"))
    files_obj = data.get("files")
    if not isinstance(files_obj, dict):
        raise ValueError(f"Coverage JSON missing 'files' object: {path}")
    out: dict[str, dict[str, set[int]]] = {}
    for raw_path, meta in files_obj.items():
        if not isinstance(meta, dict):
            continue
        rel = _normalize_cov_path(str(raw_path), repo)
        executed = {int(ln) for ln in meta.get("executed_lines", [])}
        missing = {int(ln) for ln in meta.get("missing_lines", [])}
        executable = executed | missing
        entry = out.setdefault(rel, {"executed_lines": set(), "executable_lines": set()})
        entry["executed_lines"].update(executed)
        entry["executable_lines"].update(executable)
    return out


def diff_coverage_json(
    expected: dict[str, dict[str, set[int]]],
    actual: dict[str, dict[str, set[int]]],
) -> dict[str, object]:
    """Compare per-file covered and executable line sets between coverage JSON reports."""
    exp_files = set(expected)
    act_files = set(actual)
    only_in_pytest = sorted(exp_files - act_files)
    only_in_ryjin = sorted(act_files - exp_files)
    file_diffs: dict[str, dict[str, list[int]]] = {}
    for rel in sorted(exp_files & act_files):
        exp_exec = expected[rel]["executed_lines"]
        act_exec = actual[rel]["executed_lines"]
        exp_stmt = expected[rel]["executable_lines"]
        act_stmt = actual[rel]["executable_lines"]
        entry: dict[str, list[int]] = {}
        if exp_exec != act_exec:
            miss = sorted(exp_exec - act_exec)
            extra = sorted(act_exec - exp_exec)
            if miss:
                entry["executed_missing_in_ryjin"] = miss
            if extra:
                entry["executed_extra_in_ryjin"] = extra
        if exp_stmt != act_stmt:
            miss = sorted(exp_stmt - act_stmt)
            extra = sorted(act_stmt - exp_stmt)
            if miss:
                entry["executable_missing_in_ryjin"] = miss
            if extra:
                entry["executable_extra_in_ryjin"] = extra
        if entry:
            file_diffs[rel] = entry
    diffs: dict[str, object] = {}
    if only_in_pytest:
        diffs["only_in_pytest"] = only_in_pytest
    if only_in_ryjin:
        diffs["only_in_ryjin"] = only_in_ryjin
    if file_diffs:
        diffs["files"] = file_diffs
    return diffs


def build_pytest_command(
    *,
    python: str,
    junit_path: Path,
    ignore_addopts: bool,
    check_cov: bool,
    cov_source: str | None,
    cov_config: str | None,
    cov_json_path: Path | None,
    mark_flags: list[str],
    ignore_flags: list[str],
    targets: list[str],
) -> list[str]:
    cmd = [
        python,
        "-m",
        "pytest",
        "-q",
        "-o",
        "junit_family=xunit2",
        f"--junitxml={junit_path}",
    ]
    if ignore_addopts:
        cmd.extend(["-o", "addopts="])
    if check_cov and cov_json_path is not None:
        cmd.append(f"--cov={cov_source}" if cov_source else "--cov")
        cmd.append(f"--cov-report=json:{cov_json_path}")
        if cov_config is not None:
            cmd.append(f"--cov-config={cov_config}")
    cmd.extend([*mark_flags, *ignore_flags, *targets])
    return cmd


def build_ryjin_command(
    *,
    ryjin: Path,
    repo: Path,
    python: str,
    workers: int,
    cold: bool,
    junit_path: Path,
    ignore_addopts: bool,
    check_cov: bool,
    cov_source: str | None,
    cov_config: str | None,
    cov_json_path: Path | None,
    mark_flags: list[str],
    ignore_flags: list[str],
    targets: list[str],
) -> list[str]:
    cmd = [
        str(ryjin),
        "--root",
        str(repo),
        "run",
        "-n",
        str(workers),
        "--llm",
        "--python",
        python,
        "-o",
        "junit_family=xunit2",
        f"--junitxml={junit_path}",
    ]
    if cold:
        cmd.append("--cold")
    else:
        cmd.append("--warm")
    if ignore_addopts:
        cmd.extend(["-o", "addopts="])
    if check_cov and cov_json_path is not None:
        cmd.append(f"--cov={cov_source}" if cov_source else "--cov")
        cmd.append(f"--cov-report=json:{cov_json_path}")
        if cov_config is not None:
            cmd.append(f"--cov-config={cov_config}")
    cmd.extend([*mark_flags, *ignore_flags, *targets])
    return cmd


def _diff_summary_counts(py_counts: dict[str, int], ry_sum: dict[str, object]) -> dict[str, tuple[int, int]]:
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
    return diffs


def _stop_daemon(ryjin: Path, repo: Path, python: str, env: dict[str, str]) -> None:
    try:
        subprocess.run(
            [str(ryjin), "--root", str(repo), "daemon", "stop", "--python", python],
            cwd=repo,
            env=env,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            check=False,
            timeout=30,
        )
    except Exception:
        pass


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--ryjin", type=Path, required=True, help="Path to compiled `ryjin` binary")
    ap.add_argument("--repo", type=Path, required=True, help="Target Python repository root")
    ap.add_argument("--python", default=sys.executable, help="Target Python interpreter")
    ap.add_argument("-n", "--workers", type=int, default=2, help="Worker count")
    ap.add_argument("-m", "--markexpr", default=None, help="Optional pytest marker expression")
    ap.add_argument("--ignore", action="append", default=[], help="Paths to ignore")
    ap.add_argument(
        "--ignore-addopts",
        action="store_true",
        help="Pass -o addopts= to both pytest and ryjin (default preserves project addopts)",
    )
    ap.add_argument(
        "--cov",
        "--check-cov",
        dest="check_cov",
        action="store_true",
        help="Compare per-file executed and executable line sets against coverage.py JSON output",
    )
    ap.add_argument("--cov-source", default=None, help="Optional source path/module for --cov=<SRC>")
    ap.add_argument(
        "--cov-config",
        default="/dev/null",
        help="Coverage config path passed when --cov is enabled (default: /dev/null)",
    )
    ap.add_argument(
        "--no-warm",
        action="store_true",
        help="Skip the two consecutive warm daemon runs",
    )
    ap.add_argument("targets", nargs="*", help="Optional test paths")
    args = ap.parse_args(argv)

    repo = args.repo.resolve()
    ryjin = args.ryjin.resolve()
    env = os.environ.copy()
    src_dir = repo / "src"
    pypath = str(src_dir if src_dir.is_dir() else repo)
    env["PYTHONPATH"] = pypath + (f":{env['PYTHONPATH']}" if "PYTHONPATH" in env else "")

    ig_flags = [f"--ignore={p}" for p in args.ignore]
    mark_flags = ["-m", args.markexpr] if args.markexpr else []
    run_modes = [("cold", True)]
    if not args.no_warm:
        run_modes.extend([("warm1", False), ("warm2", False)])

    with tempfile.TemporaryDirectory(prefix="ryjin_oracle_") as tmp:
        tmp_dir = Path(tmp)
        py_junit = tmp_dir / "pytest.junit.xml"
        py_cov_json = (tmp_dir / "pytest.cov.json") if args.check_cov else None

        py_cmd = build_pytest_command(
            python=args.python,
            junit_path=py_junit,
            ignore_addopts=args.ignore_addopts,
            check_cov=args.check_cov,
            cov_source=args.cov_source,
            cov_config=args.cov_config if args.check_cov else None,
            cov_json_path=py_cov_json,
            mark_flags=mark_flags,
            ignore_flags=ig_flags,
            targets=args.targets,
        )
        t0 = time.perf_counter()
        py_res = subprocess.run(
            py_cmd,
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
        if not py_junit.is_file():
            print(f"FAIL: pytest did not produce JUnit XML at {py_junit}", file=sys.stderr)
            return 2
        py_nodeids = parse_junit_xml(py_junit)

        py_cov: dict[str, dict[str, set[int]]] | None = None
        if args.check_cov and py_cov_json is not None:
            if not py_cov_json.is_file():
                print(f"FAIL: pytest did not produce coverage JSON at {py_cov_json}", file=sys.stderr)
                return 2
            py_cov = parse_coverage_json(py_cov_json, repo=repo)

        py_summary_norm = {
            "passed": py_counts["passed"],
            "failed": py_counts["failed"] + py_counts["errors"],
            "skipped": py_counts["skipped"] + py_counts["xfailed"] + py_counts["xpassed"],
        }

        all_diffs: dict[str, object] = {}
        run_reports: dict[str, dict[str, object]] = {}
        try:
            for label, is_cold in run_modes:
                ry_junit = tmp_dir / f"ryjin_{label}.junit.xml"
                ry_cov_json = (tmp_dir / f"ryjin_{label}.cov.json") if args.check_cov else None
                ry_cmd = build_ryjin_command(
                    ryjin=ryjin,
                    repo=repo,
                    python=args.python,
                    workers=args.workers,
                    cold=is_cold,
                    junit_path=ry_junit,
                    ignore_addopts=args.ignore_addopts,
                    check_cov=args.check_cov,
                    cov_source=args.cov_source,
                    cov_config=args.cov_config if args.check_cov else None,
                    cov_json_path=ry_cov_json,
                    mark_flags=mark_flags,
                    ignore_flags=ig_flags,
                    targets=args.targets,
                )
                t_start = time.perf_counter()
                ry_res = subprocess.run(
                    ry_cmd,
                    cwd=repo,
                    env=env,
                    stdin=subprocess.DEVNULL,
                    capture_output=True,
                    text=True,
                    encoding="utf-8",
                    errors="replace",
                )
                ry_ms = (time.perf_counter() - t_start) * 1000.0
                if ry_res.returncode not in (0, 1, 5):
                    print(
                        f"FAIL: ryjin ({label}) exited with unexpected status {ry_res.returncode}:\n"
                        f"{ry_res.stdout}\n{ry_res.stderr}",
                        file=sys.stderr,
                    )
                    return 2
                ry_sum = parse_ryjin_summary(ry_res.stdout)
                if ry_sum is None:
                    print(
                        f"FAIL: ryjin ({label}) produced no summary JSONL:\n{ry_res.stdout}\n{ry_res.stderr}",
                        file=sys.stderr,
                    )
                    return 2

                mode_diffs: dict[str, object] = {}
                if (py_res.returncode == 0) != (ry_res.returncode == 0):
                    mode_diffs["exit_code"] = {"pytest": py_res.returncode, "ryjin": ry_res.returncode}

                count_diffs = _diff_summary_counts(py_counts, ry_sum)
                if count_diffs:
                    mode_diffs["counts"] = count_diffs

                if not ry_junit.is_file():
                    print(f"FAIL: ryjin ({label}) did not produce JUnit XML at {ry_junit}", file=sys.stderr)
                    return 2
                ry_nodeids = parse_junit_xml(ry_junit)
                nodeid_diffs = diff_nodeid_outcomes(py_nodeids, ry_nodeids)
                if nodeid_diffs:
                    mode_diffs["nodeids"] = nodeid_diffs

                if py_cov is not None and ry_cov_json is not None:
                    if not ry_cov_json.is_file():
                        print(
                            f"FAIL: ryjin ({label}) did not produce coverage JSON at {ry_cov_json}",
                            file=sys.stderr,
                        )
                        return 2
                    ry_cov = parse_coverage_json(ry_cov_json, repo=repo)
                    cov_diffs = diff_coverage_json(py_cov, ry_cov)
                    if cov_diffs:
                        mode_diffs["coverage"] = cov_diffs

                run_reports[label] = {
                    "wall_ms": round(ry_ms, 1),
                    "backend": ry_sum.get("backend"),
                    "cov_lines_hit": ry_sum.get("cov_lines_hit"),
                    "passed": int(ry_sum.get("passed", 0)),
                    "failed": int(ry_sum.get("failed", 0)),
                    "skipped": int(ry_sum.get("skipped", 0)),
                    "junit_cases": len(ry_nodeids),
                    "diffs": mode_diffs,
                }
                if mode_diffs:
                    all_diffs[label] = mode_diffs
        finally:
            if not args.no_warm:
                _stop_daemon(ryjin, repo, args.python, env)

    print(
        json.dumps(
            {
                "repo": repo.name,
                "preserve_addopts": not args.ignore_addopts,
                "check_cov": args.check_cov,
                "pytest_serial_ms": round(py_ms, 1),
                "pytest": {**py_summary_norm, "junit_cases": len(py_nodeids)},
                "runs": run_reports,
                "diffs": all_diffs,
            },
            indent=2,
        )
    )
    if all_diffs:
        print(f"PARITY FAILURE: DIFFS = {len(all_diffs)} -> {list(all_diffs.keys())}", file=sys.stderr)
        return 1
    print("PARITY OK: DIFFS = 0")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
