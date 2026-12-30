"""Pre-publish distribution and repository metadata verifier for `ryjin`.

Usage:
    python3 scripts/release_check.py metadata [--version 0.1.0]
    python3 scripts/release_check.py smoke dist/ryjin-*.whl [--install] [--version 0.1.0]
    python3 scripts/release_check.py versions dist/ [--version 0.1.0]
"""

from __future__ import annotations

import argparse
import email.parser
import json
import re
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
import tomllib
import zipfile
from pathlib import Path
from typing import NoReturn

import set_release_versions

ROOT = Path(__file__).resolve().parent.parent
EXPECTED_HEKI_GIT = "https://github.com/koxudaxi/heki"
EXPECTED_HEKI_TAG = "v0.43.2"
RUFF_CRATES = ("ruff_python_parser", "ruff_python_ast", "ruff_text_size")
CJK_RE = re.compile(r"[\u3040-\u30ff\u3400-\u4dbf\u4e00-\u9fff\uf900-\ufaff\uff66-\uff9f]")
CJK_ALLOWED: dict[str, str] = {
    "README.md": "\u96f7\u795e",
    "docs/index.md": "\u96f7\u795e",
    "docs/architecture.md": "\u96f7\u795e",
    "docs/llms.txt": "\u96f7\u795e",
    "docs/llms-full.txt": "\u96f7\u795e",
    "crates/ryjin/src/main.rs": "\u96f7\u795e",
}
TEXT_SKIP_SUFFIXES = frozenset({".png", ".jpg", ".jpeg", ".gif", ".ico", ".webp", ".woff", ".woff2", ".pdf"})

PASSING_TEST = """def add(a: int, b: int) -> int:
    return a + b


def test_add_passes() -> None:
    assert add(2, 3) == 5
"""

FAILING_TEST = """def test_intentional_failure() -> None:
    secret_token = "super-secret"
    computed_total = 1 + 1
    assert computed_total == 3, secret_token
"""

PROBE_TEST = """def compute(amount: int) -> int:
    doubled = amount * 2
    return doubled


def test_compute_probe() -> None:
    assert compute(21) == 42
"""

SNAPSHOT_TEST = """from ryjin import snapshot


def test_snap() -> None:
    assert {"ok": [1, 2]} == snapshot()
"""

FLAKY_TEST = """from pathlib import Path

STATE = Path(__file__).with_name("attempt.txt")


def test_flaky_once() -> None:
    count = int(STATE.read_text(encoding="utf-8")) if STATE.exists() else 0
    STATE.write_text(str(count + 1), encoding="utf-8")
    assert count >= 1
"""

FAIL_FAST_AND_LF_TEST = """def test_first_fails() -> None:
    assert 1 == 2


def test_second_never_runs() -> None:
    assert 1 == 1
"""

VALID_RED_MOD = """def apply_discount(price: int, pct: int) -> int:
    return price
"""

VALID_RED_TEST = """from app_calc import apply_discount


def test_discount() -> None:
    assert apply_discount(100, 20) == 80
"""


def cargo_version() -> str:
    cargo = tomllib.loads((ROOT / "crates" / "ryjin" / "Cargo.toml").read_text(encoding="utf-8"))
    return cargo["package"]["version"]


def fail(message: str) -> NoReturn:
    sys.exit(f"ryjin release check failed: {message}")


def _manifest_dep_names(cargo_toml: dict) -> set[str]:
    names: set[str] = set()
    for section in ("dependencies", "dev-dependencies", "build-dependencies"):
        table = cargo_toml.get(section)
        if isinstance(table, dict):
            names.update(table.keys())
    target_table = cargo_toml.get("target")
    if isinstance(target_table, dict):
        for spec in target_table.values():
            if isinstance(spec, dict):
                names.update(_manifest_dep_names(spec))
    return names


def check_metadata(root: Path, expected: str | None) -> None:
    errors: list[str] = []

    # 1. Version alignment across ryjin manifests and vendored heki_* version preservation.
    try:
        declared = set_release_versions.manifest_versions(root)
    except SystemExit as exc:
        errors.append(str(exc))
        declared = {}

    if declared:
        unique = set(declared.values())
        if len(unique) != 1:
            listing = ", ".join(f"{k}={v}" for k, v in sorted(declared.items()))
            errors.append(f"ryjin version mismatch across manifests: {listing}")
        if expected is not None and unique != {expected}:
            errors.append(f"expected ryjin version {expected}, found {sorted(unique)}")

    ws_cargo = tomllib.loads((root / "Cargo.toml").read_text(encoding="utf-8"))
    ws_version = ws_cargo.get("workspace", {}).get("package", {}).get("version")
    if declared and ws_version != next(iter(declared.values())):
        errors.append(
            f"workspace.package.version must match ryjin version, found {ws_version!r}"
        )
    elif expected is not None and ws_version != expected:
        errors.append(
            f"workspace.package.version expected {expected}, found {ws_version!r}"
        )

    ws_deps = ws_cargo.get("workspace", {}).get("dependencies", {})
    for crate_name in ("heki_ast", "heki_env", "heki_semantic"):
        if (root / "crates" / crate_name).exists():
            errors.append(f"crates/{crate_name} must not be vendored; consume from git tag")
        dep = ws_deps.get(crate_name, {})
        if not isinstance(dep, dict) or dep.get("git") != EXPECTED_HEKI_GIT or dep.get("tag") != EXPECTED_HEKI_TAG:
            errors.append(
                f"workspace.dependencies.{crate_name} must pin git={EXPECTED_HEKI_GIT!r} tag={EXPECTED_HEKI_TAG!r}, found {dep!r}"
            )
    heki_env_dep = ws_deps.get("heki_env", {})
    if isinstance(heki_env_dep, dict) and heki_env_dep.get("default-features") is not False:
        errors.append("workspace.dependencies.heki_env must set default-features = false")

    # 2. unsafe_code = "forbid" invariant.
    unsafe_lint = ws_cargo.get("workspace", {}).get("lints", {}).get("rust", {}).get("unsafe_code")
    if unsafe_lint != "forbid":
        errors.append(f'Cargo.toml must set [workspace.lints.rust] unsafe_code = "forbid", found {unsafe_lint!r}')

    # 3. pyproject.toml invariants.
    pyproj = tomllib.loads((root / "pyproject.toml").read_text(encoding="utf-8"))
    deps = pyproj.get("project", {}).get("dependencies", [])
    if deps:
        errors.append(f"pyproject.toml must declare zero required [project].dependencies, found {deps!r}")
    maturin = pyproj.get("tool", {}).get("maturin", {})
    if maturin.get("bindings") != "bin":
        errors.append(f'pyproject.toml must set [tool.maturin] bindings = "bin", found {maturin.get("bindings")!r}')
    if maturin.get("python-source") != "python":
        errors.append(
            f'pyproject.toml must set [tool.maturin] python-source = "python", found {maturin.get("python-source")!r}'
        )

    # 4. Dependency boundary invariants via Cargo.toml (and cargo metadata when available).
    for crate_toml_path in sorted((root / "crates").glob("*/Cargo.toml")):
        data = tomllib.loads(crate_toml_path.read_text(encoding="utf-8"))
        pkg_name = data.get("package", {}).get("name", crate_toml_path.parent.name)
        dep_names = _manifest_dep_names(data)
        if pkg_name == "ryjin" and "heki_effect" in dep_names:
            errors.append("crates/ryjin must never depend on heki_effect")
        if pkg_name != "heki_ast":
            used_ruff = sorted(dep_names.intersection(RUFF_CRATES))
            if used_ruff:
                errors.append(f"crates/{pkg_name} must not depend on {used_ruff} (heki_ast only)")

    if shutil.which("cargo"):
        meta_proc = subprocess.run(
            ["cargo", "metadata", "--locked", "--format-version", "1"],
            cwd=root,
            capture_output=True,
            text=True,
            encoding="utf-8",
            check=False,
        )
        if meta_proc.returncode != 0:
            errors.append(f"cargo metadata --locked failed: {meta_proc.stderr.strip()}")
        else:
            meta = json.loads(meta_proc.stdout)
            ws_ids = set(meta.get("workspace_members", []))
            for pkg in meta.get("packages", []):
                if pkg.get("id") not in ws_ids:
                    continue
                name = pkg.get("name")
                dep_names = {d["name"] for d in pkg.get("dependencies", [])}
                if name == "ryjin" and "heki_effect" in dep_names:
                    errors.append("cargo metadata: ryjin depends on heki_effect")
                if name != "heki_ast":
                    bad_ruff = sorted(dep_names.intersection(RUFF_CRATES))
                    if bad_ruff:
                        errors.append(f"cargo metadata: {name} depends on {bad_ruff}")

    # 5. Repository cleanliness: zero removed artifact dirs, planning docs, CJK, or internal jargon.
    ls_proc = subprocess.run(
        ["git", "ls-files", "-z"],
        cwd=root,
        capture_output=True,
        check=False,
    )
    if ls_proc.returncode != 0:
        errors.append("git ls-files failed")
    else:
        banned_dir = "bench" + "marks/"
        banned_specs_dir = "sp" + "ecs/"
        banned_doc_prefix = "docs/R" + "FC"
        banned_lean_file = "Ryjin" + "Specs.lean"
        banned_lean_re = re.compile(r"\b" + "Lean" + r"\s+4\b")
        jargon_re = re.compile(
            "|".join(
                (
                    r"\b" + "gear" + r"-1\b",
                    r"\b" + "gear" + r"1\b",
                    r"\b" + "tier" + r"-a\b",
                    r"\b" + "tier" + r"-b\b",
                    "erase" + "_sem",
                    "invariant" + r"\s+#\d*",
                )
            ),
            re.IGNORECASE,
        )
        for raw in ls_proc.stdout.decode("utf-8", "surrogateescape").split("\0"):
            if not raw:
                continue
            if raw.startswith(banned_dir):
                errors.append(f"forbidden directory tracked: {raw}")
            if raw.startswith(banned_specs_dir):
                errors.append(f"forbidden directory tracked: {raw}")
            if raw.startswith(banned_doc_prefix):
                errors.append(f"forbidden document tracked: {raw}")
            path = root / raw
            if not path.is_file() or path.suffix.lower() in TEXT_SKIP_SUFFIXES:
                continue
            try:
                text = path.read_text(encoding="utf-8")
            except UnicodeDecodeError:
                continue
            allowed = CJK_ALLOWED.get(raw)
            checked_text = text.replace(allowed, "") if allowed else text
            if CJK_RE.search(checked_text):
                errors.append(f"{raw}: contains non-English CJK characters")
            if match := jargon_re.search(text):
                errors.append(f"{raw}: contains internal codename ({match.group(0)!r})")
            if banned_lean_file in text:
                errors.append(f"{raw}: contains forbidden spec file reference")
            if banned_lean_re.search(text):
                errors.append(f"{raw}: contains forbidden spec language reference")

    if errors:
        fail("metadata checks failed:\n  " + "\n  ".join(errors))
    print(f"Metadata checks passed ({', '.join(f'{k}={v}' for k, v in sorted(declared.items()))}).")


def executable_member(wheel: zipfile.ZipFile, name: str) -> str:
    exe = "ryjin.exe" if ("-win" in name or "win_" in name or "win32" in name) else "ryjin"
    members = [
        m
        for m in wheel.namelist()
        if Path(m).parent.name == "scripts" and Path(m).parent.parent.name.endswith(".data")
    ]
    if [Path(m).name for m in members] != [exe]:
        fail(f"{name}: expected `{exe}` under `*.data/scripts/`, found {members}")
    if wheel.getinfo(members[0]).file_size == 0:
        fail(f"{name}: `{members[0]}` is empty")
    return members[0]


def installed(wheel_path: Path, tmp: Path) -> tuple[Path, Path]:
    venv = tmp / "venv"
    subprocess.run(["uv", "venv", "--quiet", str(venv)], check=True)
    subprocess.run(
        ["uv", "pip", "install", "--quiet", "--python", str(venv), str(wheel_path)],
        check=True,
    )
    if sys.platform == "win32":
        exe = venv / "Scripts" / "ryjin.exe"
        vpy = venv / "Scripts" / "python.exe"
    else:
        exe = venv / "bin" / "ryjin"
        vpy = venv / "bin" / "python"
    if not exe.is_file():
        fail(f"installing {wheel_path.name} did not create {exe}")
    return exe, vpy


def extracted(wheel: zipfile.ZipFile, member: str, tmp: Path) -> Path:
    exe = Path(wheel.extract(member, tmp))
    exe.chmod(exe.stat().st_mode | stat.S_IXUSR)
    return exe


def run_cmd(exe: Path, *args: str, cwd: Path | None = None) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [str(exe), *args],
        cwd=cwd,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        check=False,
    )


def _parse_jsonl(stdout: str) -> list[dict]:
    events = []
    for line in stdout.splitlines():
        line = line.strip()
        if not line:
            continue
        try:
            obj = json.loads(line)
        except ValueError:
            continue
        if isinstance(obj, dict):
            events.append(obj)
    return events


def smoke(wheel_path: Path, install: bool, expected: str, python_exe: str | None = None) -> None:
    py_bin = python_exe or sys.executable
    with zipfile.ZipFile(wheel_path) as wheel, tempfile.TemporaryDirectory() as tmp_name:
        tmp = Path(tmp_name)
        member = executable_member(wheel, wheel_path.name)
        if install:
            exe, venv_py = installed(wheel_path, tmp)
            cap_check = subprocess.run(
                [str(venv_py), "-c", "from ryjin.pydantic_ai import RyjinCapability; assert RyjinCapability"],
                capture_output=True,
                text=True,
                encoding="utf-8",
                errors="replace",
                check=False,
            )
            if cap_check.returncode != 0:
                fail(
                    f"importing RyjinCapability from installed wheel failed:\n"
                    f"{cap_check.stdout}{cap_check.stderr}"
                )
        else:
            exe = extracted(wheel, member, tmp)

        ver = run_cmd(exe, "--version")
        if ver.returncode != 0 or ver.stdout.strip() != f"ryjin {expected}":
            fail(
                f"`ryjin --version` printed {ver.stdout!r} (exit {ver.returncode}), "
                f"expected `ryjin {expected}`"
            )

        proj = tmp / "smoke_proj"
        (proj / "tests").mkdir(parents=True)
        (proj / "pyproject.toml").write_text('[project]\nname = "smoke"\nversion = "0.0.0"\n', encoding="utf-8")
        (proj / "tests" / "test_sample.py").write_text(PASSING_TEST, encoding="utf-8")

        # 1. Zero-import Rust AST collection smoke check.
        col = run_cmd(exe, "--root", str(proj), "collect")
        if col.returncode != 0 or "1 test defs" not in col.stdout:
            fail(f"`ryjin collect` failed (exit {col.returncode}): {col.stdout}{col.stderr}")

        # 2. If target Python has pytest installed, verify omitted-`run`, `--llm --locals`, and `--probe`.
        has_pytest = (
            subprocess.run([py_bin, "-c", "import pytest"], capture_output=True).returncode == 0
        )
        if has_pytest:
            ok_run = run_cmd(exe, "--root", str(proj), "--cold", "-n", "1", "--python", py_bin)
            if ok_run.returncode != 0 or "1 passed" not in ok_run.stdout:
                fail(
                    f"omitted-`run` on passing suite exited {ok_run.returncode}:\n"
                    f"{ok_run.stdout}{ok_run.stderr}"
                )

            (proj / "tests" / "test_sample.py").write_text(FAILING_TEST, encoding="utf-8")
            bad_run = run_cmd(
                exe,
                "--root",
                str(proj),
                "--cold",
                "-n",
                "1",
                "--llm",
                "--locals",
                "--python",
                py_bin,
            )
            if bad_run.returncode == 0:
                fail("omitted-`run` on failing suite unexpectedly exited 0")
            fail_events = [e for e in _parse_jsonl(bad_run.stdout) if e.get("t") == "fail"]
            if not fail_events or not fail_events[0].get("locals"):
                fail(f"`--llm --locals` did not capture failure locals:\n{bad_run.stdout}{bad_run.stderr}")

            (proj / "tests" / "test_sample.py").write_text(PROBE_TEST, encoding="utf-8")
            probe_run = run_cmd(
                exe,
                "--root",
                str(proj),
                "--cold",
                "-n",
                "1",
                "--llm",
                "--probe",
                "test_sample:compute",
                "--vars",
                "amount",
                "--python",
                py_bin,
            )
            if probe_run.returncode != 0:
                fail(f"`--probe` run failed (exit {probe_run.returncode}):\n{probe_run.stdout}{probe_run.stderr}")
            probe_events = [e for e in _parse_jsonl(probe_run.stdout) if e.get("t") == "probe"]
            if not probe_events:
                fail(f"`--probe` emitted no JSONL probe event:\n{probe_run.stdout}{probe_run.stderr}")

            # 3. Built-in `ryjin.snapshot` uninitialized failure, `--snapshot-update`, and pass.
            (proj / "tests" / "test_sample.py").write_text(SNAPSHOT_TEST, encoding="utf-8")
            uninit = run_cmd(exe, "--root", str(proj), "--cold", "-n", "1", "--python", py_bin)
            if uninit.returncode == 0 or "Uninitialized ryjin.snapshot()" not in uninit.stdout:
                fail(
                    f"uninitialized snapshot() did not fail as expected (exit {uninit.returncode}):\n"
                    f"{uninit.stdout}{uninit.stderr}"
                )
            snap_upd = run_cmd(
                exe,
                "--root",
                str(proj),
                "--cold",
                "-n",
                "1",
                "--snapshot-update",
                "--python",
                py_bin,
            )
            if snap_upd.returncode != 0:
                fail(f"`--snapshot-update` failed (exit {snap_upd.returncode}):\n{snap_upd.stdout}{snap_upd.stderr}")
            updated_src = (proj / "tests" / "test_sample.py").read_text(encoding="utf-8")
            if "snapshot({'ok': [1, 2]})" not in updated_src:
                fail(f"`--snapshot-update` wrote unexpected source:\n{updated_src}")
            snap_ok = run_cmd(exe, "--root", str(proj), "--cold", "-n", "1", "--python", py_bin)
            if snap_ok.returncode != 0 or "1 passed" not in snap_ok.stdout:
                fail(f"updated snapshot did not pass (exit {snap_ok.returncode}):\n{snap_ok.stdout}{snap_ok.stderr}")

            # 4. Flaky `--reruns 1` plus supervisor-aggregated `--junitxml` and `--ctrf`.
            (proj / "tests" / "test_sample.py").write_text(FLAKY_TEST, encoding="utf-8")
            junit_path = proj / "junit.xml"
            ctrf_path = proj / "ctrf.json"
            flaky_run = run_cmd(
                exe,
                "--root",
                str(proj),
                "--cold",
                "-n",
                "1",
                "--reruns",
                "1",
                "--junitxml",
                str(junit_path),
                "--ctrf",
                str(ctrf_path),
                "--python",
                py_bin,
            )
            if flaky_run.returncode != 0 or "1 passed" not in flaky_run.stdout:
                fail(
                    f"`--reruns 1 --junitxml --ctrf` failed (exit {flaky_run.returncode}):\n"
                    f"{flaky_run.stdout}{flaky_run.stderr}"
                )
            junit_txt = junit_path.read_text(encoding="utf-8")
            if "<testsuite" not in junit_txt or 'tests="1"' not in junit_txt or 'failures="0"' not in junit_txt:
                fail(f"unexpected JUnit XML report:\n{junit_txt}")
            ctrf_data = json.loads(ctrf_path.read_text(encoding="utf-8"))
            if (
                ctrf_data.get("results", {}).get("tool", {}).get("version") != expected
                or ctrf_data.get("results", {}).get("summary", {}).get("flaky") != 1
                or not ctrf_data.get("results", {}).get("tests", [{}])[0].get("flaky")
            ):
                fail(f"unexpected CTRF JSON report:\n{ctrf_data}")

            # 5. `-x` fail-fast stop and `--lf` last-failed re-run via `.pytest_cache`.
            (proj / "tests" / "test_sample.py").write_text(FAIL_FAST_AND_LF_TEST, encoding="utf-8")
            x_run = run_cmd(exe, "--root", str(proj), "--cold", "-n", "1", "-x", "--python", py_bin)
            if x_run.returncode == 0 or "1 failed" not in x_run.stdout or "1 passed" in x_run.stdout:
                fail(
                    f"`-x` fail-fast run did not stop on first failure (exit {x_run.returncode}):\n"
                    f"{x_run.stdout}{x_run.stderr}"
                )
            lf_cache = proj / ".pytest_cache" / "v" / "cache" / "lastfailed"
            if not lf_cache.is_file():
                fail(f"`-x` run did not write `.pytest_cache/v/cache/lastfailed`:\n{x_run.stdout}{x_run.stderr}")
            lf_data = json.loads(lf_cache.read_text(encoding="utf-8"))
            if not any("test_first_fails" in k for k in lf_data) or any(
                "test_second_never_runs" in k for k in lf_data
            ):
                fail(f"`-x` wrote unexpected lastfailed cache {lf_data!r}:\n{x_run.stdout}{x_run.stderr}")
            lf_run = run_cmd(exe, "--root", str(proj), "--cold", "-n", "1", "--lf", "--python", py_bin)
            if lf_run.returncode == 0 or "1 failed" not in lf_run.stdout or "1 passed" in lf_run.stdout:
                fail(
                    f"`--lf` did not re-run only the failed test (exit {lf_run.returncode}):\n"
                    f"{lf_run.stdout}{lf_run.stderr}"
                )

            # 6. `--expect-red` verifies valid_red exits 0 and emits failure diagnostics.
            (proj / "app_calc.py").write_text(VALID_RED_MOD, encoding="utf-8")
            (proj / "tests" / "test_sample.py").write_text(VALID_RED_TEST, encoding="utf-8")
            red_run = run_cmd(
                exe,
                "--root",
                str(proj),
                "--cold",
                "-n",
                "1",
                "--expect-red",
                "--llm",
                "--locals",
                "--python",
                py_bin,
            )
            if red_run.returncode != 0:
                fail(
                    f"`--expect-red` on valid_red failed (exit {red_run.returncode}):\n"
                    f"{red_run.stdout}{red_run.stderr}"
                )
            red_events = _parse_jsonl(red_run.stdout)
            red_sum = next((e for e in red_events if e.get("t") == "summary"), {})
            red_fail = next((e for e in red_events if e.get("t") == "fail"), {})
            if (
                red_sum.get("red_status") != "valid_red"
                or red_fail.get("stage") != "call"
                or red_fail.get("hit_project_code") is not True
            ):
                fail(f"unexpected `--expect-red` JSONL output:\n{red_run.stdout}{red_run.stderr}")

    mode = "installed" if install else "extracted"
    print(f"{wheel_path.name}: `ryjin {expected}` verified ({mode}).")


def wheel_version(path: Path) -> str:
    with zipfile.ZipFile(path) as wheel:
        metadata = [m for m in wheel.namelist() if m.endswith(".dist-info/METADATA")]
        if len(metadata) != 1:
            fail(f"{path.name}: expected one `.dist-info/METADATA`, found {metadata}")
        return email.parser.HeaderParser().parsestr(wheel.read(metadata[0]).decode("utf-8"))["Version"]


def sdist_version(path: Path) -> str:
    with tarfile.open(path) as sdist:
        pkg_info = [m for m in sdist.getnames() if m.count("/") == 1 and m.endswith("/PKG-INFO")]
        if len(pkg_info) != 1:
            fail(f"{path.name}: expected one top-level `PKG-INFO`, found {pkg_info}")
        data = sdist.extractfile(pkg_info[0])
        assert data is not None
        return email.parser.HeaderParser().parsestr(data.read().decode("utf-8"))["Version"]


def versions(dist: Path, version: str) -> None:
    from packaging.version import InvalidVersion, Version

    try:
        expected = Version(version)
    except InvalidVersion:
        fail(f"{version!r} is not a valid PEP 440 version")
    wheels = sorted(dist.glob("*.whl"))
    sdists = sorted(dist.glob("*.tar.gz"))
    if not wheels or len(sdists) != 1:
        fail(f"expected wheels and one sdist in {dist}, found {wheels + sdists}")
    declared = {w.name: wheel_version(w) for w in wheels}
    declared[sdists[0].name] = sdist_version(sdists[0])

    wrong = {where: v for where, v in declared.items() if Version(v) != expected}
    if wrong:
        listing = "\n".join(f"  {where}: {v}" for where, v in wrong.items())
        fail(f"distribution versions differ from {expected}:\n{listing}")
    print(f"Every distribution declares {expected} ({len(declared)} distributions).")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    commands = parser.add_subparsers(dest="command", required=True)
    meta_p = commands.add_parser("metadata", help="verify manifests, invariants, and repo cleanliness")
    meta_p.add_argument("--root", type=Path, default=ROOT)
    smoke_p = commands.add_parser("smoke", help="verify wheel binary and execution")
    smoke_p.add_argument("wheel", type=Path)
    smoke_p.add_argument("--install", action="store_true", help="install via uv before running")
    smoke_p.add_argument("--python", help="Python interpreter with pytest for execution check")
    ver_p = commands.add_parser("versions", help="verify all distributions declare the tag version")
    ver_p.add_argument("dist", type=Path)
    for p in (meta_p, smoke_p, ver_p):
        p.add_argument("--version", help="expected release version without leading `v`")
    args = parser.parse_args(argv)
    if args.command == "metadata":
        check_metadata(args.root.resolve(), args.version)
    elif args.command == "smoke":
        expected = args.version or cargo_version()
        smoke(args.wheel.resolve(), args.install, expected, args.python)
    else:
        expected = args.version or cargo_version()
        versions(args.dist, expected)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
