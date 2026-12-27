"""Tests for `scripts/update_benchmarks.py`."""

from __future__ import annotations

import json
import sys
import xml.etree.ElementTree as ET
from pathlib import Path

SCRIPTS = Path(__file__).resolve().parent.parent
if str(SCRIPTS) not in sys.path:
    sys.path.insert(0, str(SCRIPTS))

import update_benchmarks as ub  # noqa: E402


def _sample_data() -> dict:
    versions = {
        "python": "3.14.10",
        "platform": "macOS-27.2.1-arm64",
        "pytest": "9.2.0",
        "xdist": "3.9.0",
        "pytest_cov": "7.1.0",
        "coverage": "7.18.0",
    }
    return {
        "meta": {
            "cores": 12,
            "python_version": "3.14.10",
            "platform": "macOS-27.2.1-arm64",
            "ryjin_version": "0.4.0",
            "rounds": 5,
            "rounds_label": "median of 5 runs",
        },
        "suites": [
            {
                "key": "packaging",
                "slug": "pypa/packaging",
                "commit": ub.SUITES[0].commit,
                "oracle_ok": True,
                "versions": versions,
                "rounds_cov": 5,
                "rounds_nocov": 5,
                "cov": {
                    "pure_floor": 1.00,
                    "ryjin_warm": 2.25,
                    "ryjin_cold": 4.50,
                    "pytest_sysmon": 11.20,
                    "pytest_ctrace": 17.50,
                },
                "nocov": {
                    "ryjin_warm": 1.90,
                    "ryjin_cold": 4.00,
                    "pytest": 10.60,
                },
            },
            {
                "key": "click",
                "slug": "pallets/click",
                "commit": ub.SUITES[1].commit,
                "oracle_ok": True,
                "versions": versions,
                "rounds_cov": 5,
                "rounds_nocov": 5,
                "cov": {
                    "pure_floor": 0.18,
                    "ryjin_warm": 0.65,
                    "ryjin_cold": 1.05,
                    "pytest_sysmon": 2.75,
                    "pytest_ctrace": 3.70,
                },
                "nocov": {
                    "ryjin_warm": 0.42,
                    "ryjin_cold": 0.72,
                    "pytest": 2.50,
                },
            },
            {
                "key": "fastapi",
                "slug": "fastapi/fastapi",
                "commit": ub.SUITES[2].commit,
                "oracle_ok": False,
                "versions": {**versions, "pytest": "9.1.1"},
                "rounds_cov": 5,
                "rounds_nocov": 5,
                "cov": {
                    "pure_floor": 5.80,
                    "ryjin_warm": 6.50,
                    "ryjin_cold": 6.80,
                    "pytest_sysmon": 13.00,
                    "pytest_ctrace": 14.80,
                },
                "nocov": {
                    "ryjin_warm": 6.10,
                    "ryjin_cold": 6.40,
                    "pytest": 11.50,
                },
            },
            {
                "key": "drf",
                "slug": "encode/django-rest-framework",
                "commit": ub.SUITES[3].commit,
                "oracle_ok": True,
                "versions": versions,
                "rounds_cov": 5,
                "rounds_nocov": 5,
                "cov": {
                    "pure_floor": 0.90,
                    "ryjin_warm": 1.35,
                    "ryjin_cold": 1.85,
                    "pytest_sysmon": 2.90,
                    "pytest_ctrace": 3.80,
                },
                "nocov": {
                    "ryjin_warm": 1.25,
                    "ryjin_cold": 1.65,
                    "pytest": 2.50,
                },
            },
        ],
    }


def test_from_json_renders_valid_svgs_and_comparison_doc(tmp_path: Path) -> None:
    json_path = tmp_path / "results.json"
    json_path.write_text(json.dumps(_sample_data()), encoding="utf-8")

    assert ub.main(["--from-json", str(json_path), "--root", str(tmp_path)]) == 0

    for theme in ("light", "dark"):
        svg_path = tmp_path / "docs" / "assets" / f"benchmark-{theme}.svg"
        assert svg_path.is_file()
        svg_text = svg_path.read_text(encoding="utf-8")
        root = ET.fromstring(svg_text)
        assert root.tag.endswith("svg")
        assert 'height="754"' in svg_text
        assert "encode/django-rest-framework" in svg_text
        assert "median of 5 runs" in svg_text
        assert "ryjin 0.4.0" in svg_text
        assert "2.25s" in svg_text
        assert "(1.00s + 1.25s)" in svg_text
        assert "(5.80s + 0.70s)" in svg_text
        assert "(0.90s + 0.45s)" in svg_text

    comp = (tmp_path / "docs" / "comparison.md").read_text(encoding="utf-8")
    assert "**`ryjin`**: `0.4.0`" in comp
    assert "## Four-suite results" in comp
    assert "## Async I/O & enterprise database / ORM suites" in comp
    assert "| `pypa/packaging` | 4.50s | 11.20s | 17.50s |" in comp
    assert "| `fastapi/fastapi` | 5.80s | **0.70s** | 1.00s |" in comp
    assert "| `encode/django-rest-framework` | 1.85s | 2.90s | 3.80s |" in comp
    assert "python3 scripts/update_benchmarks.py --ryjin target/dist/ryjin" in comp
    assert "| Capability | `ryjin 0.4.0` |" in comp
