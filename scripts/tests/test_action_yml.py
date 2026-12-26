"""Tests for `action.yml` and `.github/workflows/conformance.yml`."""

from __future__ import annotations

import hashlib
import os
import re
import shlex
import stat
import sys
import textwrap
import types
import zipfile
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parent.parent.parent
ACTION_YML = ROOT / "action.yml"
CONFORMANCE_YML = ROOT / ".github" / "workflows" / "conformance.yml"
SHA_PIN_RE = re.compile(r"^[^@\s]+@[0-9a-f]{40}$")
HEREDOC_RE = re.compile(r"- <<'EOF'\n(.*?)\n([ \t]*)EOF", re.DOTALL)


def _extract_run_blocks(text: str) -> list[str]:
    blocks: list[str] = []
    lines = text.splitlines()
    idx = 0
    while idx < len(lines):
        line = lines[idx]
        match = re.match(r"^(\s*)(?:-\s+)?run:\s*(.*)$", line)
        if not match:
            idx += 1
            continue
        indent = len(match.group(1))
        rest = match.group(2).strip()
        if rest and not rest.startswith(("|", ">")):
            blocks.append(rest)
            idx += 1
            continue
        buf: list[str] = []
        idx += 1
        while idx < len(lines):
            nxt = lines[idx]
            if not nxt.strip():
                buf.append("")
                idx += 1
                continue
            nxt_indent = len(nxt) - len(nxt.lstrip(" "))
            if nxt_indent <= indent:
                break
            buf.append(nxt)
            idx += 1
        blocks.append(textwrap.dedent("\n".join(buf)))
    return blocks


def _extract_uses_refs(text: str) -> list[str]:
    refs: list[str] = []
    for line in text.splitlines():
        match = re.match(r"^\s*(?:-\s+)?uses:\s*(\S+)", line)
        if match:
            refs.append(match.group(1))
    return refs


def _extract_section_keys(text: str, section: str) -> set[str]:
    keys: set[str] = set()
    lines = text.splitlines()
    in_section = False
    for line in lines:
        if not in_section:
            if line == f"{section}:":
                in_section = True
            continue
        if line and not line.startswith(" "):
            break
        match = re.match(r"^  ([A-Za-z0-9_-]+):\s*$", line)
        if match:
            keys.add(match.group(1))
    return keys


def _load_python_heredoc(index: int) -> types.ModuleType:
    text = ACTION_YML.read_text(encoding="utf-8")
    matches = list(HEREDOC_RE.finditer(text))
    assert len(matches) > index, f"Expected Python heredoc #{index} in action.yml"
    source = textwrap.dedent(matches[index].group(1))
    module = types.ModuleType(f"action_script_{index}")
    exec(compile(source, f"action.yml#heredoc{index}", "exec"), module.__dict__)
    return module


def test_action_declares_required_inputs_and_outputs() -> None:
    text = ACTION_YML.read_text(encoding="utf-8")
    assert _extract_section_keys(text, "inputs") == {"version", "cache", "working-directory", "args"}
    assert _extract_section_keys(text, "outputs") == {"version", "ryjin-path"}
    assert 'using: "composite"' in text


@pytest.mark.parametrize("path", [ACTION_YML, CONFORMANCE_YML])
def test_no_template_injection_in_run_blocks(path: Path) -> None:
    blocks = _extract_run_blocks(path.read_text(encoding="utf-8"))
    assert blocks, f"Expected run blocks in {path.name}"
    for block in blocks:
        assert "${{" not in block, f"Found template expression inside run block of {path.name}:\n{block}"


@pytest.mark.parametrize("path", [ACTION_YML, CONFORMANCE_YML])
def test_all_uses_pinned_to_full_commit_shas(path: Path) -> None:
    refs = _extract_uses_refs(path.read_text(encoding="utf-8"))
    assert refs, f"Expected uses references in {path.name}"
    for ref in refs:
        assert SHA_PIN_RE.match(ref), f"Unpinned action reference in {path.name}: {ref}"


@pytest.mark.parametrize(
    ("runner_os", "runner_arch", "musl", "matching", "non_matching"),
    [
        (
            "Linux",
            "X64",
            False,
            "ryjin-0.3.0-py3-none-manylinux_2_28_x86_64.whl",
            "ryjin-0.3.0-py3-none-musllinux_1_2_x86_64.whl",
        ),
        (
            "Linux",
            "X64",
            True,
            "ryjin-0.3.0-py3-none-musllinux_1_2_x86_64.whl",
            "ryjin-0.3.0-py3-none-manylinux_2_28_x86_64.whl",
        ),
        (
            "Linux",
            "ARM64",
            False,
            "ryjin-0.3.0-py3-none-manylinux_2_28_aarch64.whl",
            "ryjin-0.3.0-py3-none-manylinux_2_28_x86_64.whl",
        ),
        (
            "macOS",
            "ARM64",
            False,
            "ryjin-0.3.0-py3-none-macosx_11_0_arm64.whl",
            "ryjin-0.3.0-py3-none-macosx_10_12_x86_64.whl",
        ),
        (
            "macOS",
            "X64",
            False,
            "ryjin-0.3.0-py3-none-macosx_10_12_x86_64.whl",
            "ryjin-0.3.0-py3-none-macosx_11_0_arm64.whl",
        ),
        (
            "Windows",
            "X64",
            False,
            "ryjin-0.3.0-py3-none-win_amd64.whl",
            "ryjin-0.3.0-py3-none-win32.whl",
        ),
    ],
)
def test_installer_wheel_matching_and_extraction(
    tmp_path: Path,
    runner_os: str,
    runner_arch: str,
    musl: bool,
    matching: str,
    non_matching: str,
) -> None:
    installer = _load_python_heredoc(0)
    assert installer.matches_wheel(matching, runner_os, runner_arch, musl=musl)
    assert not installer.matches_wheel(non_matching, runner_os, runner_arch, musl=musl)

    exe_name = "ryjin.exe" if runner_os == "Windows" else "ryjin"
    payload = f"mock-binary-{runner_os}-{runner_arch}".encode("utf-8")
    wheel_path = tmp_path / matching
    with zipfile.ZipFile(wheel_path, "w") as zf:
        zf.writestr(f"ryjin-0.3.0.data/scripts/{exe_name}", payload)
        zf.writestr("ryjin-0.3.0.dist-info/METADATA", "Name: ryjin\nVersion: 0.3.0\n")

    installer.verify_sha256(wheel_path, hashlib.sha256(wheel_path.read_bytes()).hexdigest())
    with pytest.raises(ValueError, match="SHA-256 mismatch"):
        installer.verify_sha256(wheel_path, "0" * 64)

    out_dir = tmp_path / f"bin-{runner_os}-{runner_arch}-{int(musl)}"
    exe_path = installer.extract_ryjin_binary(wheel_path, out_dir, runner_os)
    assert exe_path == out_dir / exe_name
    assert exe_path.read_bytes() == payload
    if runner_os != "Windows" and sys.platform != "win32":
        assert stat.S_IMODE(exe_path.stat().st_mode) & stat.S_IXUSR


def test_installer_resolve_version_precedence_and_validation() -> None:
    installer = _load_python_heredoc(0)

    def fail_fetch(_url: str, _headers: dict | None) -> dict:
        raise AssertionError("network lookup should not run")

    assert installer.resolve_version("v0.3.0", "main", "", fetch_json=fail_fetch) == "0.3.0"
    assert installer.resolve_version("0.3.0-rc.1", "main", "", fetch_json=fail_fetch) == "0.3.0-rc.1"
    assert installer.resolve_version("", "v0.3.0", "", fetch_json=fail_fetch) == "0.3.0"
    with pytest.raises(ValueError, match="Invalid ryjin version"):
        installer.resolve_version("0.3.0; rm -rf /", "main", "", fetch_json=fail_fetch)

    seen_urls: list[str] = []

    def fallback_fetch(url: str, _headers: dict | None) -> dict:
        seen_urls.append(url)
        if "api.github.com" in url:
            raise OSError("rate limited")
        return {"info": {"version": "0.3.0"}}

    assert installer.resolve_version("", "main", "tok", fetch_json=fallback_fetch) == "0.3.0"
    assert any("api.github.com" in u for u in seen_urls)
    assert any("pypi.org/pypi/ryjin/json" in u for u in seen_urls)


def test_runner_shlex_splitting(tmp_path: Path) -> None:
    runner = _load_python_heredoc(2)
    out_file = tmp_path / "argv.txt"
    script = tmp_path / "record_args.py"
    script.write_text(
        f"import json, pathlib, sys\npathlib.Path({str(out_file)!r}).write_text(json.dumps(sys.argv[1:]), encoding='utf-8')\n",
        encoding="utf-8",
    )
    assert (
        runner.run_ryjin(
            sys.executable,
            f'{shlex.quote(str(script))} --cold -k "fast and not slow" -n 2',
        )
        == 0
    )
    assert out_file.read_text(encoding="utf-8") == '["--cold", "-k", "fast and not slow", "-n", "2"]'

    assert (
        runner.run_ryjin(
            sys.executable,
            f'"{script}" tests\\test_app.py -k="foo bar" --root="C:\\my repo"',
            runner_os="Windows",
        )
        == 0
    )
    assert out_file.read_text(encoding="utf-8") == '["tests\\\\test_app.py", "-k=foo bar", "--root=C:\\\\my repo"]'


def test_action_cache_partitions_by_python_identity_and_runner_supports_py39(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    text = (ROOT / "action.yml").read_text(encoding="utf-8")
    assert "steps.python-id.outputs.python-key" in text
    assert text.count("steps.python-id.outputs.python-key") >= 2
    assert "from __future__ import annotations" in text
    py_id = _load_python_heredoc(1)
    key = py_id._probe_python_key(sys.executable)
    assert key.startswith(f"{sys.implementation.name}-{sys.version_info[0]}.{sys.version_info[1]}.")
    assert key.endswith(("-gil0", "-gil1"))
    assert py_id._probe_python_key(None) == "unknown-python"

    # Explicit --python overrides take precedence over .venv and PATH.
    assert py_id._extract_python_override("--cold --python /opt/py314t tests/") == "/opt/py314t"
    assert py_id._extract_python_override('-n 2 --python="/opt/py313"') == "/opt/py313"
    assert (
        py_id._extract_python_override(
            r'--python="C:\Program Files\Python\python.exe" tests/',
            runner_os="Windows",
        )
        == r"C:\Program Files\Python\python.exe"
    )
    assert py_id._extract_python_override("tests/ -- --python /ignored") is None
    assert py_id._candidate_python("--python /opt/py314t tests/") == os.path.abspath("/opt/py314t")

    # Ancestor uv workspace `.venv-314t` is discovered from a member directory.
    ws_root = tmp_path / "ws"
    member = ws_root / "packages" / "alpha"
    member.mkdir(parents=True)
    (ws_root / "pyproject.toml").write_text(
        '[tool.uv.workspace]\nmembers = ["packages/*"]\n',
        encoding="utf-8",
    )
    ws_py = ws_root / ".venv-314t" / "bin" / "python"
    ws_py.parent.mkdir(parents=True)
    ws_py.write_text("#!/bin/sh\n", encoding="utf-8")
    ws_py.chmod(0o755)
    monkeypatch.chdir(member)
    monkeypatch.delenv("VIRTUAL_ENV", raising=False)
    assert py_id._candidate_python("tests/") == str(ws_py.resolve())
    # Install-only invocations must not select or execute checkout-local interpreters.
    local_py = member / ".venv" / "bin" / "python"
    local_py.parent.mkdir(parents=True)
    local_py.write_text("#!/bin/sh\nexit 1\n", encoding="utf-8")
    local_py.chmod(0o755)
    assert py_id._candidate_python("--cov") == str(local_py.resolve())
    install_only_cand = py_id._candidate_python("")
    assert install_only_cand != str(local_py.resolve())
    assert install_only_cand != str(ws_py.resolve())
    monkeypatch.setenv("VIRTUAL_ENV", str(member / ".venv"))
    assert py_id._candidate_python("") != str(local_py.resolve())

    # Lexical containment rejects a symlink inside the checkout pointing outside.
    external_bin = tmp_path / "external_python"
    external_bin.write_text("#!/bin/sh\nexit 1\n", encoding="utf-8")
    external_bin.chmod(0o755)
    symlink_venv = member / "symvenv" / "bin" / "python"
    symlink_venv.parent.mkdir(parents=True)
    symlink_venv.symlink_to(external_bin)
    assert py_id._is_inside_dir(symlink_venv, member) is True

    # --root selects the target repository's interpreter before cwd.
    other_repo = tmp_path / "other_repo"
    other_py = other_repo / ".venv" / "bin" / "python"
    other_py.parent.mkdir(parents=True)
    other_py.write_text("#!/bin/sh\n", encoding="utf-8")
    other_py.chmod(0o755)
    assert py_id._extract_root_override(f'--root "{other_repo}" tests/') == str(other_repo)
    assert py_id._candidate_python(f'--root "{other_repo}" tests/') == os.path.abspath(str(other_py))
    assert py_id._candidate_python(f"--root={other_repo} tests/") == os.path.abspath(str(other_py))

    # Install-only exclusion uses GITHUB_WORKSPACE (checkout root) even from another subdir.
    monkeypatch.setenv("GITHUB_WORKSPACE", str(ws_root))
    ws_venv_py = ws_root / ".venv" / "bin" / "python"
    ws_venv_py.parent.mkdir(parents=True)
    ws_venv_py.write_text("#!/bin/sh\nexit 1\n", encoding="utf-8")
    ws_venv_py.chmod(0o755)
    monkeypatch.setenv("VIRTUAL_ENV", str(ws_root / ".venv"))
    monkeypatch.chdir(other_repo)
    assert py_id._candidate_python("") != os.path.abspath(str(ws_venv_py))


def test_installer_detects_musl_loader_bytes(tmp_path: Path) -> None:
    installer = _load_python_heredoc(0)
    assert installer.detect_musl(exe_bytes=b"\x7fELF/lib/ld-musl-x86_64.so.1\x00", lib_root=tmp_path) is True
    (tmp_path / "ld-musl-x86_64.so.1").write_bytes(b"")
    assert installer.detect_musl(exe_bytes=b"\x7fELF/lib64/ld-linux-x86-64.so.2\x00", lib_root=tmp_path) is False


def test_installer_requires_github_release_sha256_and_https_redirects(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    installer = _load_python_heredoc(0)
    wheel_name = "ryjin-0.3.0-py3-none-manylinux_2_28_x86_64.whl"

    def fake_get_json(_url: str, _headers: dict | None = None) -> dict:
        return {
            "assets": [
                {
                    "name": wheel_name,
                    "browser_download_url": f"https://github.com/koxudaxi/ryjin/releases/download/v0.3.0/{wheel_name}",
                    "digest": "",
                }
            ]
        }

    def fake_download(_url: str, dest: Path, _headers: dict | None = None) -> None:
        dest.write_bytes(b"placeholder")

    monkeypatch.setattr(installer, "_http_get_json", fake_get_json)
    monkeypatch.setattr(installer, "_download_file", fake_download)
    with pytest.raises(ValueError, match="missing sha256 digest"):
        installer._download_from_github_release("0.3.0", "Linux", "X64", "", tmp_path)
    assert not (tmp_path / wheel_name).exists()

    handler = installer._HttpsOnlyRedirectHandler()
    req = installer.urllib.request.Request("https://example.com/start")
    with pytest.raises(ValueError, match="non-HTTPS redirect"):
        handler.redirect_request(req, None, 302, "Found", {}, "http://evil.example/wheel.whl")
    redirected = handler.redirect_request(
        req, None, 302, "Found", {}, "https://objects.githubusercontent.com/wheel.whl"
    )
    assert redirected is not None
    assert redirected.full_url == "https://objects.githubusercontent.com/wheel.whl"
