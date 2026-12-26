"""Tests for `scripts/diff_oracle.py`."""

from __future__ import annotations

import json
import subprocess
import sys
from pathlib import Path

import pytest

SCRIPTS = Path(__file__).resolve().parent.parent
if str(SCRIPTS) not in sys.path:
    sys.path.insert(0, str(SCRIPTS))

import diff_oracle as oracle  # noqa: E402


def _write_junit(path: Path, body: str) -> Path:
    path.write_text(
        f'<?xml version="1.0" encoding="utf-8"?><testsuites><testsuite name="pytest">{body}</testsuite></testsuites>',
        encoding="utf-8",
    )
    return path


def test_parse_junit_xml_classifies_all_outcomes(tmp_path: Path) -> None:
    junit = _write_junit(
        tmp_path / "junit.xml",
        "".join(
            [
                '<testcase classname="tests.test_a" name="test_pass" file="tests/test_a.py" time="0.001"/>',
                '<testcase classname="tests.test_a" name="test_fail" file="tests/test_a.py" time="0.002">'
                '<failure message="boom">trace</failure></testcase>',
                '<testcase classname="tests.test_a" name="test_err" file="tests/test_a.py" time="0.003">'
                '<error message="setup boom">trace</error></testcase>',
                '<testcase classname="tests.test_a" name="test_skip" file="tests/test_a.py" time="0.001">'
                '<skipped type="pytest.skip" message="skip me">skip me</skipped></testcase>',
                '<testcase classname="tests.test_a" name="test_xfail" file="tests/test_a.py" time="0.001">'
                '<skipped type="pytest.xfail" message="known bug">known bug</skipped></testcase>',
                '<testcase classname="tests.test_a" name="test_xpass" file="tests/test_a.py" time="0.001">'
                '<skipped type="pytest.xpass" message="unexpected pass">unexpected pass</skipped></testcase>',
            ]
        ),
    )
    outcomes = oracle.parse_junit_xml(junit)
    assert outcomes == {
        "tests.test_a::test_pass": "passed",
        "tests.test_a::test_fail": "failed",
        "tests.test_a::test_err": "error",
        "tests.test_a::test_skip": "skipped",
        "tests.test_a::test_xfail": "xfailed",
        "tests.test_a::test_xpass": "xpassed",
    }


def test_diff_nodeid_outcomes_reports_missing_extra_and_mismatched() -> None:
    expected = {
        "tests.test_a::test_ok": "passed",
        "tests.test_a::test_only_py": "skipped",
        "tests.test_a::test_flip": "xfailed",
    }
    actual = {
        "tests.test_a::test_ok": "passed",
        "tests.test_a::test_only_ry": "passed",
        "tests.test_a::test_flip": "skipped",
    }
    assert oracle.diff_nodeid_outcomes(expected, expected) == {}
    diffs = oracle.diff_nodeid_outcomes(expected, actual)
    assert diffs == {
        "only_in_pytest": ["tests.test_a::test_only_py"],
        "only_in_ryjin": ["tests.test_a::test_only_ry"],
        "mismatched": {"tests.test_a::test_flip": {"pytest": "xfailed", "ryjin": "skipped"}},
    }


def test_coverage_json_parsing_and_diffing(tmp_path: Path) -> None:
    repo = tmp_path / "repo"
    repo.mkdir()
    py_cov_path = tmp_path / "py_cov.json"
    ry_cov_path = tmp_path / "ry_cov.json"
    py_cov_path.write_text(
        json.dumps(
            {
                "files": {
                    str(repo / "src/pkg/mod.py"): {
                        "executed_lines": [1, 2, 4],
                        "missing_lines": [3],
                    },
                    "src/pkg/only_py.py": {
                        "executed_lines": [1],
                        "missing_lines": [],
                    },
                }
            }
        ),
        encoding="utf-8",
    )
    ry_cov_path.write_text(
        json.dumps(
            {
                "files": {
                    "src/pkg/mod.py": {
                        "executed_lines": [1, 2, 3],
                        "missing_lines": [4, 5],
                    },
                    "src/pkg/only_ry.py": {
                        "executed_lines": [10],
                        "missing_lines": [],
                    },
                }
            }
        ),
        encoding="utf-8",
    )
    py_cov = oracle.parse_coverage_json(py_cov_path, repo=repo)
    ry_cov = oracle.parse_coverage_json(ry_cov_path, repo=repo)
    assert oracle.diff_coverage_json(py_cov, py_cov) == {}
    diffs = oracle.diff_coverage_json(py_cov, ry_cov)
    assert diffs == {
        "only_in_pytest": ["src/pkg/only_py.py"],
        "only_in_ryjin": ["src/pkg/only_ry.py"],
        "files": {
            "src/pkg/mod.py": {
                "executed_missing_in_ryjin": [4],
                "executed_extra_in_ryjin": [3],
                "executable_extra_in_ryjin": [5],
            }
        },
    }


def test_command_builders_preserve_addopts_by_default(tmp_path: Path) -> None:
    junit = tmp_path / "j.xml"
    cov = tmp_path / "c.json"
    py_default = oracle.build_pytest_command(
        python="python3",
        junit_path=junit,
        ignore_addopts=False,
        check_cov=False,
        cov_source=None,
        cov_config=None,
        cov_json_path=None,
        mark_flags=[],
        ignore_flags=[],
        targets=["tests"],
    )
    assert "addopts=" not in py_default
    assert "--cov" not in py_default

    py_cov = oracle.build_pytest_command(
        python="python3",
        junit_path=junit,
        ignore_addopts=True,
        check_cov=True,
        cov_source="pkg",
        cov_config="/dev/null",
        cov_json_path=cov,
        mark_flags=["-m", "not slow"],
        ignore_flags=["--ignore=tests/slow"],
        targets=["tests"],
    )
    assert "addopts=" in py_cov
    assert "--cov=pkg" in py_cov
    assert f"--cov-report=json:{cov}" in py_cov
    assert "--cov-config=/dev/null" in py_cov

    ry_warm = oracle.build_ryjin_command(
        ryjin=Path("/bin/ryjin"),
        repo=tmp_path,
        python="python3",
        workers=4,
        cold=False,
        junit_path=junit,
        ignore_addopts=False,
        check_cov=True,
        cov_source=None,
        cov_config="/dev/null",
        cov_json_path=cov,
        mark_flags=[],
        ignore_flags=[],
        targets=["tests"],
    )
    assert "--cold" not in ry_warm
    assert "--warm" in ry_warm
    assert "addopts=" not in ry_warm
    assert "--cov" in ry_warm
    assert f"--cov-report=json:{cov}" in ry_warm


def test_main_runs_cold_and_two_warm_runs_and_stops_daemon(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    repo = tmp_path / "repo"
    repo.mkdir()
    ryjin_bin = tmp_path / "ryjin"
    ryjin_bin.write_text("#!/bin/sh\n", encoding="utf-8")
    calls: list[list[str]] = []

    def fake_run(cmd, **_kwargs):
        calls.append(list(cmd))
        junit_arg = next((tok.split("=", 1)[1] for tok in cmd if tok.startswith("--junitxml=")), None)
        cov_arg = next((tok.split(":", 1)[1] for tok in cmd if tok.startswith("--cov-report=json:")), None)
        if junit_arg:
            _write_junit(
                Path(junit_arg),
                '<testcase classname="tests.test_ok" name="test_one" file="tests/test_ok.py" time="0.001"/>',
            )
        if cov_arg:
            Path(cov_arg).write_text(
                json.dumps({"files": {"pkg/a.py": {"executed_lines": [1, 2], "missing_lines": [3]}}}),
                encoding="utf-8",
            )
        if cmd[0] == sys.executable:
            return subprocess.CompletedProcess(cmd, 0, "1 passed in 0.01s\n", "")
        if "daemon" in cmd and "stop" in cmd:
            return subprocess.CompletedProcess(cmd, 0, "", "")
        summary = json.dumps({"t": "summary", "backend": "subinterp", "passed": 1, "failed": 0, "skipped": 0})
        return subprocess.CompletedProcess(cmd, 0, f"{summary}\n", "")

    monkeypatch.setattr(oracle.subprocess, "run", fake_run)
    rc = oracle.main(["--ryjin", str(ryjin_bin), "--repo", str(repo), "--python", sys.executable, "--cov"])
    assert rc == 0
    out = capsys.readouterr().out
    assert "PARITY OK: DIFFS = 0" in out
    payload = json.loads(out.rsplit("\nPARITY OK:", 1)[0])
    assert payload["preserve_addopts"] is True
    assert payload["check_cov"] is True
    assert list(payload["runs"].keys()) == ["cold", "warm1", "warm2"]
    assert "addopts=" not in " ".join(calls[0])
    assert "--cold" in calls[1]
    assert "--cold" not in calls[2]
    assert "--cold" not in calls[3]
    assert calls[-1][3:5] == ["daemon", "stop"]


def test_main_detects_warm_state_retention_and_still_stops_daemon(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    repo = tmp_path / "repo"
    repo.mkdir()
    ryjin_bin = tmp_path / "ryjin"
    ryjin_bin.write_text("#!/bin/sh\n", encoding="utf-8")
    calls: list[list[str]] = []
    ryjin_run_idx = 0

    def fake_run(cmd, **_kwargs):
        nonlocal ryjin_run_idx
        calls.append(list(cmd))
        junit_arg = next((tok.split("=", 1)[1] for tok in cmd if tok.startswith("--junitxml=")), None)
        if cmd[0] == sys.executable:
            _write_junit(Path(junit_arg), '<testcase classname="tests.test_ok" name="test_one"/>')
            return subprocess.CompletedProcess(cmd, 0, "1 passed in 0.01s\n", "")
        if "daemon" in cmd and "stop" in cmd:
            return subprocess.CompletedProcess(cmd, 0, "", "")
        ryjin_run_idx += 1
        if ryjin_run_idx == 3:
            _write_junit(
                Path(junit_arg),
                '<testcase classname="tests.test_ok" name="test_one"><failure message="dirty">boom</failure></testcase>',
            )
            summary = json.dumps({"t": "summary", "backend": "subinterp", "passed": 0, "failed": 1, "skipped": 0})
            return subprocess.CompletedProcess(cmd, 1, f"{summary}\n", "")
        _write_junit(Path(junit_arg), '<testcase classname="tests.test_ok" name="test_one"/>')
        summary = json.dumps({"t": "summary", "backend": "subinterp", "passed": 1, "failed": 0, "skipped": 0})
        return subprocess.CompletedProcess(cmd, 0, f"{summary}\n", "")

    monkeypatch.setattr(oracle.subprocess, "run", fake_run)
    rc = oracle.main(["--ryjin", str(ryjin_bin), "--repo", str(repo), "--python", sys.executable])
    assert rc == 1
    captured = capsys.readouterr()
    assert "PARITY FAILURE" in captured.err
    payload = json.loads(captured.out)
    assert "warm2" in payload["diffs"]
    assert payload["diffs"]["warm2"]["nodeids"]["mismatched"] == {
        "tests.test_ok::test_one": {"pytest": "passed", "ryjin": "failed"}
    }
    assert calls[-1][3:5] == ["daemon", "stop"]
