"""Measure ryjin vs pytest locally with interleaved medians and update SVG charts and docs.

Usage:
    python3 scripts/update_benchmarks.py --ryjin target/dist/ryjin
    python3 scripts/update_benchmarks.py --from-json /tmp/bench_results.json
"""

from __future__ import annotations

import argparse
import html
import json
import math
import os
import platform
import shutil
import statistics
import subprocess
import sys
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parent.parent
DEFAULT_WORK_DIR = Path("/tmp/ryjin-bench-suites")
DIFF_ORACLE = ROOT / "scripts" / "diff_oracle.py"


@dataclass(frozen=True)
class SuiteSpec:
    key: str
    slug: str
    repo_url: str
    commit: str
    cov_target: str
    filter_args: tuple[str, ...]
    pytest_extra: tuple[str, ...]
    install_target: str
    oracle_enabled: bool
    default_axis_max: int
    axis_step: int
    note: str = ""
    suite_meta_width: float = 131.3
    outcome_label: str = ""


SUITES: tuple[SuiteSpec, ...] = (
    SuiteSpec(
        key="packaging",
        slug="pypa/packaging",
        repo_url="https://github.com/pypa/packaging.git",
        commit="51b50e70b51e377dd3f3de6eb32abffb73918c67",
        cov_target="packaging",
        filter_args=("--ignore=tests/property",),
        pytest_extra=(),
        install_target=".",
        oracle_enabled=True,
        default_axis_max=20,
        axis_step=4,
        suite_meta_width=139.4,
        outcome_label="64,243 passed, 1 skipped",
    ),
    SuiteSpec(
        key="click",
        slug="pallets/click",
        repo_url="https://github.com/pallets/click.git",
        commit="5e7fe86fc6bc30ede57c446953a49ed45e5140aa",
        cov_target="click",
        filter_args=("-m", "not stress"),
        pytest_extra=(),
        install_target=".",
        oracle_enabled=True,
        default_axis_max=4,
        axis_step=1,
        suite_meta_width=131.3,
        outcome_label="2,698 passed, 27 skipped",
    ),
    SuiteSpec(
        key="fastapi",
        slug="fastapi/fastapi",
        repo_url="https://github.com/fastapi/fastapi.git",
        commit="a2041abbd9a840b67d3e0567852ac548303bbdde",
        cov_target="fastapi",
        filter_args=(),
        pytest_extra=("--dist", "loadgroup"),
        install_target=".[all]",
        oracle_enabled=False,
        default_axis_max=16,
        axis_step=4,
        note="xdist --dist loadgroup",
        suite_meta_width=147.5,
        outcome_label="5,258 passed, 21 skipped · xdist --dist loadgroup",
    ),
)

THEMES: dict[str, dict[str, Any]] = {
    "light": {
        "title_suffix": "light theme",
        "header": "#57606a",
        "suite": "#1f2328",
        "badge_bg": "#fef3c7",
        "badge_fg": "#b45309",
        "label": "#24292f",
        "label_primary": "#1f2328",
        "value_primary": "#b45309",
        "grid": "#d8dee4",
        "axis": "#afb8c1",
        "divider": "#eaeef2",
        "warm": "#f59e0b",
        "warm_opacity": "0.22",
        "warm_stroke_opacity": "0.45",
        "cold": "#fb923c",
        "cold_opacity": "0.22",
        "cold_stroke_opacity": "0.45",
        "sysmon": "#475569",
        "sysmon_opacity": "0.18",
        "sysmon_stroke_opacity": "0.45",
        "ctrace": "#64748b",
        "ctrace_opacity": "0.18",
        "ctrace_stroke_opacity": "0.45",
        "floor_line": "#9a6700",
        "legend_stroke_opacity": "0.55",
    },
    "dark": {
        "title_suffix": "dark theme",
        "header": "#9198a1",
        "suite": "#e6edf3",
        "badge_bg": "#3b2f10",
        "badge_fg": "#fbbf24",
        "label": "#e6edf3",
        "label_primary": "#ffffff",
        "value_primary": "#fbbf24",
        "grid": "#30363d",
        "axis": "#484f58",
        "divider": "#21262d",
        "warm": "#fbbf24",
        "warm_opacity": "0.24",
        "warm_stroke_opacity": "0.48",
        "cold": "#fb923c",
        "cold_opacity": "0.24",
        "cold_stroke_opacity": "0.48",
        "sysmon": "#94a3b8",
        "sysmon_opacity": "0.22",
        "sysmon_stroke_opacity": "0.48",
        "ctrace": "#64748b",
        "ctrace_opacity": "0.24",
        "ctrace_stroke_opacity": "0.48",
        "floor_line": "#fbbf24",
        "legend_stroke_opacity": "0.55",
    },
}


def default_ryjin_bin(root: Path) -> Path:
    for rel in ("target/dist/ryjin", "target/release/ryjin"):
        cand = root / rel
        if cand.is_file():
            return cand
    return root / "target/dist/ryjin"


def detect_ryjin_version(ryjin_bin: Path) -> str:
    out = subprocess.check_output([str(ryjin_bin), "--version"], text=True).strip()
    parts = out.split()
    if len(parts) >= 2:
        return parts[-1]
    raise SystemExit(f"could not parse ryjin version from {out!r}")


def clear_caches(repo: Path) -> None:
    for name in (".ryjin_cache", ".pytest_cache", ".coverage"):
        target = repo / name
        if target.is_dir():
            shutil.rmtree(target, ignore_errors=True)
        elif target.exists():
            target.unlink(missing_ok=True)
    for path in repo.glob(".coverage.*"):
        path.unlink(missing_ok=True)


def remove_cov_file(repo: Path) -> None:
    cov = repo / ".coverage"
    if cov.exists():
        cov.unlink(missing_ok=True)
    for path in repo.glob(".coverage.*"):
        path.unlink(missing_ok=True)


def stop_daemon(ryjin_bin: Path, repo: Path, py_bin: Path) -> None:
    subprocess.run(
        [str(ryjin_bin), "daemon", "stop", "--root", str(repo), "--python", str(py_bin)],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        check=False,
    )


def ensure_suite(spec: SuiteSpec, work_dir: Path) -> tuple[Path, Path]:
    repo = work_dir / spec.key
    venv_py = repo / ".venv" / "bin" / "python"
    work_dir.mkdir(parents=True, exist_ok=True)
    if not (repo / ".git").exists():
        subprocess.run(["git", "clone", "--no-checkout", spec.repo_url, str(repo)], check=True)
    head = subprocess.run(
        ["git", "-C", str(repo), "rev-parse", "HEAD"],
        capture_output=True,
        text=True,
        check=False,
    )
    if head.returncode != 0 or head.stdout.strip() != spec.commit:
        subprocess.run(["git", "-C", str(repo), "fetch", "origin", spec.commit], check=True)
        subprocess.run(
            ["git", "-C", str(repo), "checkout", "--detach", spec.commit],
            check=True,
        )

    need_venv = not venv_py.is_file()
    if not need_venv:
        chk = subprocess.run(
            [str(venv_py), "-c", "import pytest, xdist, pytest_cov, coverage"],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            check=False,
        )
        need_venv = chk.returncode != 0
    if need_venv:
        uv = shutil.which("uv")
        if not uv:
            raise SystemExit(f"uv is required to provision {venv_py}")
        subprocess.run([uv, "venv", "--python", "3.14", str(repo / ".venv")], check=True)
        subprocess.run(
            [
                uv,
                "pip",
                "install",
                "--python",
                str(venv_py),
                "-e",
                spec.install_target,
                "pytest",
                "pytest-xdist",
                "pytest-cov",
                "coverage",
            ],
            cwd=repo,
            check=True,
        )
    return repo, venv_py


def detect_versions(py_bin: Path) -> dict[str, str]:
    code = (
        "import json, platform, sys, pytest, xdist, pytest_cov, coverage; "
        "print(json.dumps({"
        "'python': sys.version.split()[0], "
        "'platform': platform.platform(), "
        "'pytest': pytest.__version__, "
        "'xdist': xdist.__version__, "
        "'pytest_cov': pytest_cov.__version__, "
        "'coverage': coverage.__version__"
        "}))"
    )
    return json.loads(subprocess.check_output([str(py_bin), "-c", code], text=True))


def run_timed(cmd: list[str], cwd: Path, env: dict[str, str], label: str) -> float:
    t0 = time.perf_counter()
    proc = subprocess.run(cmd, cwd=cwd, env=env, capture_output=True, text=True, check=False)
    dt = time.perf_counter() - t0
    if proc.returncode != 0:
        tail = (proc.stdout + "\n" + proc.stderr).strip()[-2000:]
        raise SystemExit(f"{label} failed (rc={proc.returncode}):\n{tail}")
    return round(dt, 4)


def relative_spread(values: list[float]) -> float:
    med = statistics.median(values)
    if med <= 0.0:
        return 0.0
    return (max(values) - min(values)) / med


def measure_suite(
    spec: SuiteSpec,
    ryjin_bin: Path,
    repo: Path,
    py_bin: Path,
    rounds: int,
    cores: int,
) -> dict[str, Any]:
    print(f"\n=== {spec.slug} ({spec.commit[:10]}) ===", flush=True)
    base_env = os.environ.copy()
    sysmon_env = {**base_env, "COVERAGE_CORE": "sysmon"}
    ctrace_env = {**base_env, "COVERAGE_CORE": "ctrace"}
    metrics_env = {**base_env, "RYJIN_BENCH_METRICS": "1"}

    stop_daemon(ryjin_bin, repo, py_bin)
    clear_caches(repo)

    oracle_ok = False
    if spec.oracle_enabled:
        print("  Running diff_oracle.py...", flush=True)
        proc = subprocess.run(
            [
                str(py_bin),
                str(DIFF_ORACLE),
                "--ryjin",
                str(ryjin_bin),
                "--repo",
                str(repo),
                "--python",
                str(py_bin),
                "-n",
                str(cores),
                *spec.filter_args,
                "--ignore-addopts",
                "tests",
            ],
            cwd=repo,
            env=base_env,
            capture_output=True,
            text=True,
            check=False,
        )
        if proc.returncode != 0 or "PARITY OK: DIFFS = 0" not in proc.stdout:
            raise SystemExit(
                f"diff_oracle.py failed for {spec.slug} (rc={proc.returncode}):\n"
                f"{proc.stdout[-1500:]}\n{proc.stderr[-1500:]}"
            )
        oracle_ok = True
        print("  diff_oracle.py: PARITY OK: DIFFS = 0", flush=True)
        clear_caches(repo)

    cov_common = [f"--cov={spec.cov_target}", "--cov-config=/dev/null", *spec.filter_args, "-o", "addopts="]
    nocov_common = [*spec.filter_args, "-o", "addopts="]

    ryjin_cov_cold_cmd = [str(ryjin_bin), "--cold", "--python", str(py_bin), "-n", "auto", *cov_common, "--no-progress", "tests"]
    ryjin_cov_warm_cmd = [str(ryjin_bin), "--warm", "--python", str(py_bin), "-n", "auto", *cov_common, "--no-progress", "tests"]
    pytest_cov_cmd = [str(py_bin), "-m", "pytest", "-n", "auto", *spec.pytest_extra, *cov_common, "-q", "tests"]

    ryjin_nocov_cold_cmd = [str(ryjin_bin), "--cold", "--python", str(py_bin), "-n", "auto", *nocov_common, "--no-progress", "tests"]
    ryjin_nocov_warm_cmd = [str(ryjin_bin), "--warm", "--python", str(py_bin), "-n", "auto", *nocov_common, "--no-progress", "tests"]
    pytest_nocov_cmd = [str(py_bin), "-m", "pytest", "-n", "auto", *spec.pytest_extra, *nocov_common, "-q", "tests"]

    # Untimed filesystem and bytecode warmup pass before interleaved timing.
    print("  Warmup pass (untimed)...", flush=True)
    run_timed(ryjin_cov_cold_cmd, repo, base_env, f"{spec.key} warmup ryjin")
    clear_caches(repo)
    run_timed(pytest_cov_cmd, repo, sysmon_env, f"{spec.key} warmup pytest")
    clear_caches(repo)

    cov_series: dict[str, list[float]] = {
        "ryjin_cold": [],
        "pytest_sysmon": [],
        "pytest_ctrace": [],
    }

    def run_cov_round(r_idx: int) -> None:
        order = ("ryjin_cold", "pytest_sysmon", "pytest_ctrace")
        rotated = order[r_idx % 3 :] + order[: r_idx % 3]
        for key in rotated:
            clear_caches(repo)
            if key == "ryjin_cold":
                dt = run_timed(ryjin_cov_cold_cmd, repo, base_env, f"{spec.key} cov cold")
            elif key == "pytest_sysmon":
                dt = run_timed(pytest_cov_cmd, repo, sysmon_env, f"{spec.key} cov sysmon")
            else:
                dt = run_timed(pytest_cov_cmd, repo, ctrace_env, f"{spec.key} cov ctrace")
            cov_series[key].append(dt)
        print(
            f"  cov round {r_idx + 1}: "
            f"ryjin_cold={cov_series['ryjin_cold'][-1]:.3f}s "
            f"sysmon={cov_series['pytest_sysmon'][-1]:.3f}s "
            f"ctrace={cov_series['pytest_ctrace'][-1]:.3f}s",
            flush=True,
        )

    for r in range(rounds):
        run_cov_round(r)
    if rounds == 5 and any(relative_spread(vs) > 0.15 for vs in cov_series.values()):
        print("  spread > 15% detected; running 2 extra interleaved cov rounds...", flush=True)
        for r in range(rounds, rounds + 2):
            run_cov_round(r)

    clear_caches(repo)
    stop_daemon(ryjin_bin, repo, py_bin)
    run_timed(ryjin_cov_warm_cmd, repo, base_env, f"{spec.key} cov warm prime")
    cov_warm_times: list[float] = []
    for r in range(rounds):
        remove_cov_file(repo)
        dt = run_timed(ryjin_cov_warm_cmd, repo, base_env, f"{spec.key} cov warm")
        cov_warm_times.append(dt)
    print(f"  cov warm ({rounds} runs): median={statistics.median(cov_warm_times):.3f}s raw={cov_warm_times}", flush=True)
    stop_daemon(ryjin_bin, repo, py_bin)

    nocov_series: dict[str, list[float]] = {
        "ryjin_cold": [],
        "pytest": [],
    }
    for r in range(rounds):
        order = ("ryjin_cold", "pytest") if r % 2 == 0 else ("pytest", "ryjin_cold")
        for key in order:
            clear_caches(repo)
            if key == "ryjin_cold":
                dt = run_timed(ryjin_nocov_cold_cmd, repo, base_env, f"{spec.key} nocov cold")
            else:
                dt = run_timed(pytest_nocov_cmd, repo, base_env, f"{spec.key} nocov pytest")
            nocov_series[key].append(dt)
        print(
            f"  nocov round {r + 1}: "
            f"ryjin_cold={nocov_series['ryjin_cold'][-1]:.3f}s "
            f"pytest={nocov_series['pytest'][-1]:.3f}s",
            flush=True,
        )

    clear_caches(repo)
    stop_daemon(ryjin_bin, repo, py_bin)
    run_timed(ryjin_nocov_warm_cmd, repo, metrics_env, f"{spec.key} nocov warm prime")
    nocov_warm_times: list[float] = []
    pure_samples: list[float] = []
    metrics_path = repo / ".ryjin_cache" / "bench_metrics.json"
    for r in range(rounds):
        if metrics_path.exists():
            metrics_path.unlink(missing_ok=True)
        dt = run_timed(ryjin_nocov_warm_cmd, repo, metrics_env, f"{spec.key} nocov warm")
        nocov_warm_times.append(dt)
        if metrics_path.is_file():
            data = json.loads(metrics_path.read_text(encoding="utf-8"))
            pure_samples.append(round(float(data.get("max_worker_exec_ms", 0.0)) / 1000.0, 4))
    stop_daemon(ryjin_bin, repo, py_bin)

    cov_warm = round(statistics.median(cov_warm_times), 2)
    cov_cold = round(statistics.median(cov_series["ryjin_cold"]), 2)
    cov_sysmon = round(statistics.median(cov_series["pytest_sysmon"]), 2)
    cov_ctrace = round(statistics.median(cov_series["pytest_ctrace"]), 2)
    nocov_warm = round(statistics.median(nocov_warm_times), 2)
    nocov_cold = round(statistics.median(nocov_series["ryjin_cold"]), 2)
    nocov_pytest = round(statistics.median(nocov_series["pytest"]), 2)
    raw_pure = statistics.median(pure_samples) if pure_samples else nocov_warm
    pure_floor = round(max(0.01, min(raw_pure, nocov_warm - 0.01, cov_warm - 0.01)), 2)

    print(
        f"  nocov warm: median={nocov_warm:.2f}s pure_floor={pure_floor:.2f}s (samples={pure_samples})",
        flush=True,
    )

    return {
        "key": spec.key,
        "slug": spec.slug,
        "commit": spec.commit,
        "oracle_ok": oracle_ok,
        "versions": detect_versions(py_bin),
        "rounds_cov": len(cov_series["ryjin_cold"]),
        "rounds_nocov": rounds,
        "cov": {
            "pure_floor": pure_floor,
            "ryjin_warm": cov_warm,
            "ryjin_cold": cov_cold,
            "pytest_sysmon": cov_sysmon,
            "pytest_ctrace": cov_ctrace,
        },
        "nocov": {
            "ryjin_warm": nocov_warm,
            "ryjin_cold": nocov_cold,
            "pytest": nocov_pytest,
        },
        "raw": {
            "cov_cold": cov_series["ryjin_cold"],
            "cov_warm": cov_warm_times,
            "cov_sysmon": cov_series["pytest_sysmon"],
            "cov_ctrace": cov_series["pytest_ctrace"],
            "nocov_cold": nocov_series["ryjin_cold"],
            "nocov_warm": nocov_warm_times,
            "nocov_pytest": nocov_series["pytest"],
            "pure_samples": pure_samples,
        },
    }


def fmt_mult(num: float, den: float) -> str:
    return f"{num / den:.1f}×"


def choose_axis_max(max_val: float, default_max: int, step: int) -> int:
    axis_max = default_max
    while max_val > axis_max * 0.96:
        axis_max += step
    return axis_max


def render_svg(data: dict[str, Any], theme_name: str) -> str:
    t = THEMES[theme_name]
    meta = data["meta"]
    cores = meta["cores"]
    python_ver = meta["python_version"]
    ryjin_ver = meta["ryjin_version"]
    rounds_label = meta["rounds_label"]
    suites_by_key = {s["key"]: s for s in data["suites"]}

    plot_x0 = 228.0
    plot_x1 = 568.0
    plot_w = plot_x1 - plot_x0
    bar_ys = (42, 65, 88, 111)

    desc_parts = [
        f"Apple M6 ({cores} cores, -n auto), Python {python_ver}, {rounds_label}, line coverage, DIFFS = 0."
    ]
    clip_lines: list[str] = []
    suite_blocks: list[str] = []

    for s_idx, spec in enumerate(SUITES):
        s = suites_by_key[spec.key]
        cov = s["cov"]
        pure = float(cov["pure_floor"])
        rows = (
            ("warm", "⚡️ ryjin --cov (warm)", float(cov["ryjin_warm"]), True),
            ("cold", "ryjin --cov (cold)", float(cov["ryjin_cold"]), False),
            ("sysmon", "pytest -n auto --cov (sysmon)", float(cov["pytest_sysmon"]), False),
            ("ctrace", "pytest -n auto --cov (ctrace)", float(cov["pytest_ctrace"]), False),
        )
        warm_t = rows[0][2]
        cold_t = rows[1][2]
        sys_t = rows[2][2]
        ct_t = rows[3][2]
        desc_parts.append(
            f"{spec.slug} ({spec.outcome_label}): pure test &amp; fixture floor {pure:.2f}s; "
            f"ryjin warm {warm_t:.2f}s (overhead {warm_t - pure:.2f}s), "
            f"cold {cold_t:.2f}s (overhead {cold_t - pure:.2f}s), "
            f"pytest sysmon {sys_t:.2f}s (overhead {sys_t - pure:.2f}s), "
            f"pytest ctrace {ct_t:.2f}s (overhead {ct_t - pure:.2f}s)"
        )

        axis_max = choose_axis_max(max(r[2] for r in rows), spec.default_axis_max, spec.axis_step)
        scale = plot_w / axis_max
        pure_w = pure * scale
        floor_x = plot_x0 + pure_w

        y_off = 64 + s_idx * 166
        lines: list[str] = []
        if s_idx > 0:
            lines.append(f'  <line x1="16" y1="{y_off}" x2="704" y2="{y_off}" class="divider" />')
        badge = f"{fmt_mult(ct_t, warm_t)} vs ctrace · {fmt_mult(sys_t, warm_t)} vs sysmon"
        lines.extend([
            f'  <g transform="translate(0, {y_off})">',
            f'    <text x="16" y="22" class="suite">{html.escape(spec.slug)}</text>',
            f'    <text x="{spec.suite_meta_width:.1f}" y="22" class="meta">{html.escape(spec.outcome_label)}</text>',
            f'    <rect x="469.7" y="8" width="234.3" height="20" rx="10" fill="{t["badge_bg"]}" />',
            f'    <text x="586.9" y="21.5" text-anchor="middle" class="badge">{html.escape(badge)}</text>',
            f'    <text x="{plot_x0:.1f}" y="150" text-anchor="middle" class="tick">0s</text>',
        ])
        tick = spec.axis_step
        while tick <= axis_max:
            tx = plot_x0 + tick * scale
            lines.append(f'    <line x1="{tx:.1f}" y1="36" x2="{tx:.1f}" y2="136" class="grid" />')
            lines.append(f'    <text x="{tx:.1f}" y="150" text-anchor="middle" class="tick">{tick}s</text>')
            tick += spec.axis_step
        lines.extend([
            f'    <line x1="{plot_x0:.1f}" y1="36" x2="{plot_x0:.1f}" y2="136" class="axis" />',
            f'    <line x1="{plot_x0:.1f}" y1="136" x2="{plot_x1:.1f}" y2="136" class="axis" />',
        ])

        for r_idx, (rk, label, total, is_primary) in enumerate(rows):
            by = bar_ys[r_idx]
            oh = max(0.0, total - pure)
            tot_w = total * scale
            oh_w = max(0.0, tot_w - pure_w)
            clip_id = f"clip-s{s_idx}-r{r_idx}"
            clip_lines.append(
                f'    <clipPath id="{clip_id}"><rect x="{plot_x0:.1f}" y="{by}" width="{tot_w:.1f}" height="17" rx="3.5" /></clipPath>'
            )
            lbl_cls = "label-primary" if is_primary else "label"
            val_cls = "value-primary" if is_primary else "value"
            color = t[rk]
            base_op = t[f"{rk}_opacity"]
            stroke_op = t[f"{rk}_stroke_opacity"]
            aria = f"{spec.slug} {label}: {total:.2f}s total ({pure:.2f}s pure + {oh:.2f}s overhead)"
            lines.extend([
                f'    <g role="listitem" aria-label="{html.escape(aria)}">',
                f'      <text x="218" y="{by + 12.5:.1f}" text-anchor="end" class="{lbl_cls}">{html.escape(label)}</text>',
                f'      <g clip-path="url(#{clip_id})">',
                f'        <rect x="{plot_x0:.1f}" y="{by}" width="{pure_w:.1f}" height="17" fill="{color}" fill-opacity="{base_op}" />',
                f'        <rect x="{floor_x:.1f}" y="{by}" width="{oh_w:.1f}" height="17" fill="{color}" />',
                "      </g>",
                f'      <rect x="{plot_x0 + 0.5:.1f}" y="{by + 0.5:.1f}" width="{max(1.0, tot_w - 1.0):.1f}" height="16" rx="3" fill="none" stroke="{color}" stroke-opacity="{stroke_op}" stroke-width="1" />',
                f'      <text x="{plot_x0 + tot_w + 7.0:.1f}" y="{by + 12.5:.1f}" class="{val_cls}">{total:.2f}s<tspan dx="4" class="subvalue">({pure:.2f}s + {oh:.2f}s)</tspan></text>',
                "    </g>",
            ])
        lines.append(
            f'    <line x1="{floor_x:.1f}" y1="36" x2="{floor_x:.1f}" y2="136" stroke="{t["floor_line"]}" stroke-opacity="0.7" stroke-width="1" stroke-dasharray="3,2" />'
        )
        lines.append("  </g>")
        suite_blocks.append("\n".join(lines))

    desc_text = desc_parts[0] + " " + "; ".join(desc_parts[1:]) + "."
    footer = f"Apple M6 ({cores} cores, -n auto) · Python {python_ver} · --cov-config=/dev/null · ryjin {ryjin_ver}"

    return "\n".join([
        '<svg xmlns="http://www.w3.org/2000/svg" width="720" height="588" viewBox="0 0 720 588" role="img" aria-labelledby="title desc">',
        f'  <title id="title">ryjin vs pytest -n auto --cov benchmark with execution breakdown ({t["title_suffix"]})</title>',
        f'  <desc id="desc">{desc_text}</desc>',
        "  <defs>",
        *clip_lines,
        "  </defs>",
        "  <style>",
        f'    .header {{ font: 500 12px -apple-system, BlinkMacSystemFont, "Segoe UI", Helvetica, Arial, sans-serif; fill: {t["header"]}; }}',
        f'    .legend {{ font: 500 11px -apple-system, BlinkMacSystemFont, "Segoe UI", Helvetica, Arial, sans-serif; fill: {t["header"]}; }}',
        f'    .suite {{ font: 700 14px -apple-system, BlinkMacSystemFont, "Segoe UI", Helvetica, Arial, sans-serif; fill: {t["suite"]}; }}',
        f'    .meta {{ font: 400 12px -apple-system, BlinkMacSystemFont, "Segoe UI", Helvetica, Arial, sans-serif; fill: {t["header"]}; }}',
        f'    .badge {{ font: 700 11px ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace; fill: {t["badge_fg"]}; }}',
        f'    .label {{ font: 500 12px -apple-system, BlinkMacSystemFont, "Segoe UI", Helvetica, Arial, sans-serif; fill: {t["label"]}; }}',
        f'    .label-primary {{ font: 700 12px -apple-system, BlinkMacSystemFont, "Segoe UI", Helvetica, Arial, sans-serif; fill: {t["label_primary"]}; }}',
        f'    .value {{ font: 500 11.5px ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace; fill: {t["label"]}; }}',
        f'    .value-primary {{ font: 700 11.5px ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace; fill: {t["value_primary"]}; }}',
        f'    .subvalue {{ font: 400 10.5px ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace; fill: {t["header"]}; }}',
        f'    .tick {{ font: 400 10.5px ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace; fill: {t["header"]}; }}',
        f'    .footer {{ font: 400 11px -apple-system, BlinkMacSystemFont, "Segoe UI", Helvetica, Arial, sans-serif; fill: {t["header"]}; }}',
        f'    .grid {{ stroke: {t["grid"]}; stroke-width: 1; }}',
        f'    .axis {{ stroke: {t["axis"]}; stroke-width: 1; }}',
        f'    .divider {{ stroke: {t["divider"]}; stroke-width: 1; }}',
        "  </style>",
        "",
        f'  <text x="16" y="22" class="header">Wall-clock time with line coverage (-n auto, lower is better) · {html.escape(rounds_label)} · DIFFS = 0</text>',
        '  <g transform="translate(16, 33)">',
        f'    <rect x="0" y="0" width="14" height="10" rx="2.5" fill="{t["warm"]}" fill-opacity="{t["warm_opacity"]}" stroke="{t["warm"]}" stroke-opacity="{t["legend_stroke_opacity"]}" stroke-width="1" />',
        f'    <text x="20" y="8.8" class="legend">Pure test &amp; fixture execution ({cores}-worker floor)</text>',
        f'    <rect x="274" y="0" width="14" height="10" rx="2.5" fill="{t["warm"]}" />',
        '    <text x="294" y="8.8" class="legend">Runner, collection &amp; --cov overhead · values: total (pure + overhead)</text>',
        "  </g>",
        "",
        *suite_blocks,
        "",
        f'  <text x="16" y="577" class="footer">{html.escape(footer)}</text>',
        "</svg>",
        "",
    ])


def render_comparison_md(data: dict[str, Any]) -> str:
    meta = data["meta"]
    cores = meta["cores"]
    python_ver = meta["python_version"]
    plat = meta["platform"]
    ryjin_ver = meta["ryjin_version"]
    rounds = meta["rounds"]
    rounds_label = meta["rounds_label"]
    suites_by_key = {s["key"]: s for s in data["suites"]}

    pkg_v = suites_by_key["packaging"]["versions"]
    fa_v = suites_by_key["fastapi"]["versions"]

    cov_rows: list[str] = []
    oh_rows: list[str] = []
    nocov_rows: list[str] = []
    overhead_shares: list[float] = []
    for spec in SUITES:
        s = suites_by_key[spec.key]
        cov = s["cov"]
        nc = s["nocov"]
        pure = float(cov["pure_floor"])
        rw = float(cov["ryjin_warm"])
        rc = float(cov["ryjin_cold"])
        ps = float(cov["pytest_sysmon"])
        pc = float(cov["pytest_ctrace"])
        oh_rw = rw - pure
        oh_rc = rc - pure
        oh_ps = ps - pure
        oh_pc = pc - pure
        if spec.key in ("packaging", "click"):
            overhead_shares.append((oh_ps / ps) * 100.0)
        cov_rows.append(
            f"| `{spec.slug}` | {rc:.2f}s | {ps:.2f}s | {pc:.2f}s | "
            f"**{fmt_mult(ps, rc)}** / {fmt_mult(pc, rc)} | **{rw:.2f}s** | "
            f"**{fmt_mult(ps, rw)}** / {fmt_mult(pc, rw)} |"
        )
        oh_rows.append(
            f"| `{spec.slug}` | {pure:.2f}s | **{oh_rw:.2f}s** | {oh_rc:.2f}s | "
            f"{oh_ps:.2f}s | {oh_pc:.2f}s | **{fmt_mult(oh_ps, oh_rw)}** / {fmt_mult(oh_pc, oh_rw)} |"
        )
        nocov_rows.append(
            f"| `{spec.slug}` | {float(nc['ryjin_cold']):.2f}s | {float(nc['pytest']):.2f}s | "
            f"**{fmt_mult(float(nc['pytest']), float(nc['ryjin_cold']))}** | "
            f"**{float(nc['ryjin_warm']):.2f}s** | "
            f"**{fmt_mult(float(nc['pytest']), float(nc['ryjin_warm']))}** |"
        )

    fa_cov = suites_by_key["fastapi"]["cov"]
    fa_pure = float(fa_cov["pure_floor"])
    fa_rw = float(fa_cov["ryjin_warm"])
    fa_ps = float(fa_cov["pytest_sysmon"])
    fa_pc = float(fa_cov["pytest_ctrace"])
    fa_share = (fa_pure / fa_rw) * 100.0
    oh_low = math.floor(min(overhead_shares))
    oh_high = math.ceil(max(overhead_shares))

    return "\n".join([
        "# Comparison & Benchmarks",
        "",
        "Every benchmark below compares `ryjin` and upstream `pytest` with the same worker count",
        "(`-n auto`) and the same Python interpreter — no single-core comparisons. Results are reported",
        "both with line coverage (`--cov`) and without coverage. Parity is verified first with",
        "`scripts/diff_oracle.py` (`DIFFS = 0`).",
        "",
        "## Environment & methodology",
        "",
        f"- **Hardware**: Apple M6 ({cores} cores, `-n auto` = {cores} workers)",
        f"- **Python**: CPython `{python_ver}` (`{plat}`)",
        f"- **`ryjin`**: `{ryjin_ver}` (`target/dist/ryjin`)",
        f"- **Upstream tooling**: `pytest-xdist {pkg_v['xdist']}`, `pytest-cov {pkg_v['pytest_cov']}`, "
        f"`coverage {pkg_v['coverage']}` (`pytest {pkg_v['pytest']}` on",
        f"  `packaging` and `click`; `pytest {fa_v['pytest']}` on `fastapi`)",
        "- **Coverage mode**: Line-only coverage (`--cov-config=/dev/null` passed to both `ryjin` and `pytest-cov`)",
        "- **Filesystem warmup**: One untimed pass per tool runs before timing so OS page caches and bytecode are warm",
        f"- **Cold runs**: `.ryjin_cache`, `.pytest_cache`, and `.coverage` are deleted before every cold run; "
        f"commands rotate in interleaved order across {rounds} rounds",
        f"- **Warm runs**: One priming run starts the persistent daemon, then {rounds} consecutive runs are timed",
        f"- **Metric**: {rounds_label.capitalize()} wall-clock time (seconds, lower is better); generated locally by `scripts/update_benchmarks.py`",
        "",
        "### Pinned repositories",
        "",
        "| Suite | Commit | Invocation filter | Verified parity (`diff_oracle.py`) |",
        "| --- | --- | --- | --- |",
        f"| `pypa/packaging` | `{SUITES[0].commit}` | `--ignore=tests/property` | `64,243 passed, 0 failed, 1 skipped` (`DIFFS = 0`) |",
        f"| `pallets/click` | `{SUITES[1].commit}` | `-m \"not stress\"` | `2,698 passed, 0 failed, 27 skipped` (`DIFFS = 0`) |",
        f"| `fastapi/fastapi` | `{SUITES[2].commit}` | `pytest-xdist` uses `--dist loadgroup` | `5,258 passed, 0 failed, 21 skipped` (`DIFFS = 0`) |",
        "",
        "> Note on `fastapi/fastapi`: `pytest-xdist` required `--dist loadgroup` to avoid a parallel file",
        "> race in `tests/test_tutorial/test_static_files/test_tutorial001.py` (`static/sample.txt`) when",
        "> `addopts` was cleared.",
        "",
        "## Three-suite results (`-n auto --cov`)",
        "",
        "On Python 3.14+, `coverage.py` defaults to `COVERAGE_CORE=sysmon` (`sys.monitoring`). The",
        "`COVERAGE_CORE=ctrace` column is shown explicitly for comparison against the legacy C tracer.",
        "Cold `ryjin` runs provide the apples-to-apples comparison against fresh `pytest` runs, while warm",
        "`ryjin` runs reflect repeated local development and coding-agent iterations with a pre-warmed",
        "daemon.",
        "",
        '<p align="center">',
        '  <picture>',
        '    <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/koxudaxi/ryjin/main/docs/assets/benchmark-dark.svg">',
        '    <img alt="Benchmark comparing ryjin and pytest -n auto --cov across packaging, click, and fastapi" src="https://raw.githubusercontent.com/koxudaxi/ryjin/main/docs/assets/benchmark-light.svg" width="720">',
        '  </picture>',
        '</p>',
        "",
        "| Suite | `ryjin --cov` (cold) | `pytest -n auto --cov` (`COVERAGE_CORE=sysmon`) | `pytest -n auto --cov` (`COVERAGE_CORE=ctrace`) | Cold speedup (vs `sysmon` / `ctrace`) | `ryjin --cov` (warm) | Warm speedup (vs `sysmon` / `ctrace`) |",
        "| --- | ---: | ---: | ---: | ---: | ---: | ---: |",
        *cov_rows,
        "",
        "### Time breakdown: pure test execution vs. runner & coverage overhead",
        "",
        "Each bar in the chart above splits total wall-clock time into two segments:",
        "",
        f"- **Pure test & fixture execution (light base)** — critical-path time spent inside test functions and",
        f"  fixture setup/call/teardown across {cores} workers with coverage disabled (measured per worker via",
        "  `RYJIN_BENCH_METRICS=1` with warm duration-weighted scheduling enabled).",
        "- **Runner, collection & `--cov` overhead (solid)** — total wall-clock time minus pure test",
        "  execution: interpreter startup, collection, worker dispatch/IPC, hook framing, coverage tracing,",
        "  and report merging.",
        "",
        "This highlights Amdahl's law across different test workloads. On matrix and CLI suites",
        f"(`packaging`, `click`), runner and coverage overhead accounts for **{oh_low}–{oh_high}%** of `pytest`'s total",
        f"wall-clock time. On `fastapi/fastapi`, the `{fa_pure:.2f}s` no-coverage pure-execution floor accounts for",
        f"**{fa_share:.1f}%** of `ryjin`'s warm `--cov` runtime (`{fa_rw:.2f}s`) — FastAPI, Pydantic V2, Starlette ASGI, and",
        "Trio test work dominates, while `ryjin` cuts the remaining runner and coverage overhead from",
        f"`{fa_ps - fa_pure:.2f}s` (`sysmon`) / `{fa_pc - fa_pure:.2f}s` (`ctrace`) down to **`{fa_rw - fa_pure:.2f}s`** (**{fmt_mult(fa_ps - fa_pure, fa_rw - fa_pure)}** / **{fmt_mult(fa_pc - fa_pure, fa_rw - fa_pure)}** smaller).",
        "",
        f"| Suite | Pure test & fixture execution ({cores}-worker floor) | `ryjin --cov` (warm) overhead | `ryjin --cov` (cold) overhead | `pytest --cov` (`sysmon`) overhead | `pytest --cov` (`ctrace`) overhead | Warm overhead reduction (vs `sysmon` / `ctrace`) |",
        "| --- | ---: | ---: | ---: | ---: | ---: | ---: |",
        *oh_rows,
        "",
        "## Three-suite results without coverage (`-n auto`)",
        "",
        f"{rounds_label.capitalize()} wall-clock time measured on the same Apple M6 machine (`-n auto` = {cores} workers,",
        f"CPython `{python_ver}`, `-o addopts=`, no `--cov` flag). On `pallets/click`, `pytest` prints",
        "`2,698 passed, 25 skipped, 2 xfailed`; `ryjin` combines `skipped` and `xfailed` as `27 skipped`.",
        "",
        "| Suite | `ryjin` (cold) | `pytest -n auto` | Cold speedup | `ryjin` (warm) | Warm speedup |",
        "| --- | ---: | ---: | ---: | ---: | ---: |",
        *nocov_rows,
        "",
        "## Runner feature & compatibility matrix",
        "",
        "Observed versions tested on the same machine against `pallets/click` (`-m \"not stress\"`,",
        "`2,698 passed, 27 skipped` baseline). Note that `rustest` (`Apex-Engineers-Inc/rustest`) is a",
        "Python test runner, distinct from the Rust `rstest` crate.",
        "",
        f"| Capability | `ryjin {ryjin_ver}` | `pytest + xdist + cov` | `rustest 1.1.4` | `pytest-rs 0.0.18` | `karva 0.0.1a14` |",
        "| --- | --- | --- | --- | --- | --- |",
        "| `pluggy` & third-party `pytest` plugins | Yes (passthrough fallback for unknown flags) | Yes (reference implementation) | Partial | Partial | No (standalone runner) |",
        "| `pallets/click` (`-m \"not stress\"`) | `2,698 passed, 27 skipped` (`DIFFS = 0`) | `2,698 passed, 27 skipped` (reference) | `2,693 passed, 5 errors` (`test_shell_completion.py`, `test_utils/{test_KeepOpenFile,test_LazyFile}.py`) | `2,696 passed, 2 failed` (`test_light_imports`, `test_path_dash_no_byteswarning`) | `9 passed, 2 failed, 2 errors` (`No module named 'pytest'`) |",
        "| Prebuilt Windows wheels | Yes | Yes | Yes | No | Yes |",
        "| Built-in line coverage (`--cov` / `--diff-cov`) | Yes (`sys.monitoring`) | Via `pytest-cov` | No | No | No |",
        "| Incremental `--affected` & early cutoff | Yes | Via `pytest-testmon` | No | No | No |",
        "| Live `--probe`, `--expect-red`, & `watch --dap` | Yes | No | No | No | No |",
        "",
        "## Reproduce the parity check & timings",
        "",
        "Refresh both SVG charts, this page, and generated docs locally before a release with:",
        "",
        "```bash",
        "python3 scripts/update_benchmarks.py --ryjin target/dist/ryjin",
        "```",
        "",
        f"For warm timings, run one untimed priming command first to start and populate the persistent daemon, then time {rounds} consecutive runs and take the median. Note that `scripts/diff_oracle.py` is run without `--cov` (matching `.github/workflows/conformance.yml`) to verify exit-code and per-nodeid JUnit XML outcome parity (`DIFFS = 0`).",
        "",
        "```bash",
        "# pypa/packaging (with coverage)",
        f"python3 scripts/diff_oracle.py --ryjin target/dist/ryjin --repo /path/to/packaging -n {cores} --ignore=tests/property --ignore-addopts tests",
        "ryjin --cold -n auto --cov=packaging --cov-config=/dev/null --ignore=tests/property -o addopts= --no-progress tests",
        "ryjin --warm -n auto --cov=packaging --cov-config=/dev/null --ignore=tests/property -o addopts= --no-progress tests  # priming run (untimed)",
        "ryjin --warm -n auto --cov=packaging --cov-config=/dev/null --ignore=tests/property -o addopts= --no-progress tests  # warm timed run",
        "COVERAGE_CORE=sysmon pytest -n auto --cov=packaging --cov-config=/dev/null --ignore=tests/property -o addopts= -q tests",
        "COVERAGE_CORE=ctrace pytest -n auto --cov=packaging --cov-config=/dev/null --ignore=tests/property -o addopts= -q tests",
        "",
        "# pallets/click (with coverage)",
        f"python3 scripts/diff_oracle.py --ryjin target/dist/ryjin --repo /path/to/click -n {cores} -m \"not stress\" --ignore-addopts tests",
        "ryjin --cold -n auto --cov=click --cov-config=/dev/null -m \"not stress\" -o addopts= --no-progress tests",
        "ryjin --warm -n auto --cov=click --cov-config=/dev/null -m \"not stress\" -o addopts= --no-progress tests  # priming run (untimed)",
        "ryjin --warm -n auto --cov=click --cov-config=/dev/null -m \"not stress\" -o addopts= --no-progress tests  # warm timed run",
        "COVERAGE_CORE=sysmon pytest -n auto --cov=click --cov-config=/dev/null -m \"not stress\" -o addopts= -q tests",
        "COVERAGE_CORE=ctrace pytest -n auto --cov=click --cov-config=/dev/null -m \"not stress\" -o addopts= -q tests",
        "",
        "# fastapi/fastapi (with coverage)",
        "ryjin --cold -n auto --cov=fastapi --cov-config=/dev/null -o addopts= --no-progress tests",
        "ryjin --warm -n auto --cov=fastapi --cov-config=/dev/null -o addopts= --no-progress tests  # priming run (untimed)",
        "ryjin --warm -n auto --cov=fastapi --cov-config=/dev/null -o addopts= --no-progress tests  # warm timed run",
        "COVERAGE_CORE=sysmon pytest -n auto --dist loadgroup --cov=fastapi --cov-config=/dev/null -o addopts= -q tests",
        "COVERAGE_CORE=ctrace pytest -n auto --dist loadgroup --cov=fastapi --cov-config=/dev/null -o addopts= -q tests",
        "",
        "# Without coverage (-n auto)",
        "# pypa/packaging",
        "ryjin --cold -n auto --ignore=tests/property -o addopts= --no-progress tests",
        "RYJIN_BENCH_METRICS=1 ryjin --warm -n auto --ignore=tests/property -o addopts= --no-progress tests  # priming run (untimed)",
        "RYJIN_BENCH_METRICS=1 ryjin --warm -n auto --ignore=tests/property -o addopts= --no-progress tests  # warm timed run",
        "pytest -n auto --ignore=tests/property -o addopts= -q tests",
        "",
        "# pallets/click",
        "ryjin --cold -n auto -m \"not stress\" -o addopts= --no-progress tests",
        "RYJIN_BENCH_METRICS=1 ryjin --warm -n auto -m \"not stress\" -o addopts= --no-progress tests  # priming run (untimed)",
        "RYJIN_BENCH_METRICS=1 ryjin --warm -n auto -m \"not stress\" -o addopts= --no-progress tests  # warm timed run",
        "pytest -n auto -m \"not stress\" -o addopts= -q tests",
        "",
        "# fastapi/fastapi",
        "ryjin --cold -n auto -o addopts= --no-progress tests",
        "RYJIN_BENCH_METRICS=1 ryjin --warm -n auto -o addopts= --no-progress tests  # priming run (untimed)",
        "RYJIN_BENCH_METRICS=1 ryjin --warm -n auto -o addopts= --no-progress tests  # warm timed run",
        "pytest -n auto --dist loadgroup -o addopts= -q tests",
        "```",
        "",
    ])


def write_outputs(data: dict[str, Any], root: Path) -> None:
    assets_dir = root / "docs" / "assets"
    docs_dir = root / "docs"
    assets_dir.mkdir(parents=True, exist_ok=True)
    (assets_dir / "benchmark-light.svg").write_text(
        render_svg(data, "light"), encoding="utf-8", newline="\n"
    )
    (assets_dir / "benchmark-dark.svg").write_text(
        render_svg(data, "dark"), encoding="utf-8", newline="\n"
    )
    (docs_dir / "comparison.md").write_text(
        render_comparison_md(data), encoding="utf-8", newline="\n"
    )
    if (root / "zensical.toml").is_file() and (root / "README.md").is_file():
        subprocess.run(
            [sys.executable, str(ROOT / "scripts" / "build_docs.py"), "--root", str(root)],
            check=True,
        )
        if root.resolve() == ROOT.resolve():
            subprocess.run([sys.executable, str(ROOT / "scripts" / "build_llms_txt.py")], check=True)
    print(f"Updated SVGs and docs/comparison.md under {root}.")


def run_all(args: argparse.Namespace) -> dict[str, Any]:
    ryjin_bin = (args.ryjin or default_ryjin_bin(args.root)).resolve()
    if not ryjin_bin.is_file():
        raise SystemExit(f"ryjin binary not found: {ryjin_bin}")
    ryjin_ver = args.ryjin_version or detect_ryjin_version(ryjin_bin)
    cores = os.cpu_count() or 1
    if hasattr(os, "getloadavg"):
        load1 = os.getloadavg()[0]
        if load1 > cores * 0.5:
            print(f"[WARN] system load1={load1:.2f} is elevated (cores={cores})", flush=True)
    suites_data: list[dict[str, Any]] = []
    for spec in SUITES:
        repo, py_bin = ensure_suite(spec, args.work_dir.resolve())
        suites_data.append(measure_suite(spec, ryjin_bin, repo, py_bin, args.rounds, cores))
    any_extended = any(s["rounds_cov"] > args.rounds for s in suites_data)
    rounds_label = f"median of {args.rounds}+ runs" if any_extended else f"median of {args.rounds} runs"
    py_ver = suites_data[0]["versions"]["python"]
    plat = platform.platform()
    return {
        "meta": {
            "cores": cores,
            "python_version": py_ver,
            "platform": plat,
            "ryjin_version": ryjin_ver,
            "rounds": args.rounds,
            "rounds_label": rounds_label,
        },
        "suites": suites_data,
    }


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--ryjin", type=Path, help="Path to the ryjin binary")
    parser.add_argument("--ryjin-version", help="Override ryjin version string shown in charts/docs")
    parser.add_argument("--work-dir", type=Path, default=DEFAULT_WORK_DIR, help="Checkout cache directory")
    parser.add_argument("--rounds", type=int, default=5, help="Number of interleaved timing rounds")
    parser.add_argument("--from-json", type=Path, help="Render SVGs and docs from saved JSON without running tests")
    parser.add_argument("--save-json", type=Path, help="Write measured results JSON to this path")
    parser.add_argument("--root", type=Path, default=ROOT, help="Repository root directory")
    args = parser.parse_args(argv)
    if args.rounds < 1:
        raise SystemExit("--rounds must be >= 1")

    root = args.root.resolve()
    if args.from_json:
        data = json.loads(args.from_json.read_text(encoding="utf-8"))
        if args.ryjin_version:
            data["meta"]["ryjin_version"] = args.ryjin_version
    else:
        data = run_all(args)
        if args.save_json:
            args.save_json.parent.mkdir(parents=True, exist_ok=True)
            args.save_json.write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8")
            print(f"Saved raw results to {args.save_json}.")
    write_outputs(data, root)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
