"""Tests for `scripts/set_release_versions.py`."""

from __future__ import annotations

import shutil
import sys
import tomllib
from pathlib import Path

import pytest

SCRIPTS = Path(__file__).resolve().parent.parent
if str(SCRIPTS) not in sys.path:
    sys.path.insert(0, str(SCRIPTS))

import set_release_versions as release  # noqa: E402

ROOT = SCRIPTS.parent
REPOSITORY = "https://github.com/koxudaxi/ryjin"


def _copy_checkout(tmp_path: Path) -> Path:
    checkout = tmp_path / "repo"
    (checkout / "crates" / "ryjin").mkdir(parents=True)
    (checkout / "python" / "ryjin").mkdir(parents=True)
    for rel in (
        "Cargo.toml",
        "crates/ryjin/Cargo.toml",
        "pyproject.toml",
        "Cargo.lock",
        "uv.lock",
        "python/ryjin/__init__.py",
        "CHANGELOG.md",
    ):
        shutil.copy2(ROOT / rel, checkout / rel)
    return checkout


def test_updates_ryjin_manifests_and_preserves_heki_crates(tmp_path: Path, capsys) -> None:
    checkout = _copy_checkout(tmp_path)
    before_changelog = (checkout / "CHANGELOG.md").read_text(encoding="utf-8")
    before_lock = tomllib.loads((checkout / "Cargo.lock").read_text(encoding="utf-8"))
    orig_heki = {
        pkg["name"]: pkg["version"]
        for pkg in before_lock["package"]
        if pkg["name"].startswith("heki_")
    }

    assert release.main(["99.0.0", "--root", str(checkout)]) == 0

    declared = release.manifest_versions(checkout)
    assert set(declared.values()) == {"99.0.0"}
    lock = tomllib.loads((checkout / "Cargo.lock").read_text(encoding="utf-8"))
    for pkg in lock["package"]:
        if pkg["name"].startswith("heki_"):
            assert pkg["version"] == orig_heki[pkg["name"]]
            assert pkg["version"] != "99.0.0"
        elif pkg["name"] == "ryjin" and "source" not in pkg:
            assert pkg["version"] == "99.0.0"
    uv_lock = tomllib.loads((checkout / "uv.lock").read_text(encoding="utf-8"))
    assert [pkg["version"] for pkg in uv_lock["package"] if pkg["name"] == "ryjin"] == ["99.0.0"]
    assert (checkout / "CHANGELOG.md").read_text(encoding="utf-8") == before_changelog
    assert (
        "wrote Cargo.toml, Cargo.toml, pyproject.toml, Cargo.lock, uv.lock, __init__.py."
        in capsys.readouterr().out
    )


def test_dates_changelog_and_is_idempotent(tmp_path: Path, capsys) -> None:
    checkout = _copy_checkout(tmp_path)
    (checkout / "CHANGELOG.md").write_text(
        "# Changelog\n\n## [99.0.0] - Unreleased\n\n- Notes.\n", encoding="utf-8"
    )
    assert release.main(["99.0.0", "--changelog", "2026-12-26", "--root", str(checkout)]) == 0
    dated = (checkout / "CHANGELOG.md").read_text(encoding="utf-8")
    assert "## [99.0.0] - 2026-12-26" in dated
    assert f"[99.0.0]: {REPOSITORY}/releases/tag/v99.0.0" in dated
    capsys.readouterr()

    assert release.main(["99.0.0", "--changelog", "2026-12-27", "--root", str(checkout)]) == 0
    assert (checkout / "CHANGELOG.md").read_text(encoding="utf-8") == dated
    assert capsys.readouterr().out == "99.0.0: nothing to change.\n"


def test_skips_older_release_when_manifests_are_newer(tmp_path: Path, capsys) -> None:
    checkout = _copy_checkout(tmp_path)
    release.main(["99.0.0", "--root", str(checkout)])
    (checkout / "CHANGELOG.md").write_text(
        "## [99.0.1] - Unreleased\n\n## [0.1.2] - 2026-12-25\n", encoding="utf-8"
    )
    capsys.readouterr()
    assert release.main(["0.1.2", "--changelog", "2026-12-25", "--root", str(checkout)]) == 0
    assert capsys.readouterr().out == (
        "0.1.2: the manifests declare the later 99.0.0; nothing to change.\n"
    )


def test_release_versions_order_prereleases_before_final() -> None:
    ordered = [
        "0.2.0-alpha.1",
        "0.2.0-beta.1",
        "0.2.0-rc.1",
        "0.2.0-rc.2",
        "0.2.0",
        "0.2.1",
        "0.10.0",
    ]
    keys = [release.version_order(v, "test") for v in ordered]
    assert keys == sorted(keys) and len(set(keys)) == len(keys)


@pytest.mark.parametrize(
    ("changelog", "expected"),
    [
        (
            "## [Unreleased]\n\n## [0.1.2] - Unreleased\n\n## [0.1.1] - 2026-12-22\n\n"
            f"[unreleased]: {REPOSITORY}/compare/v0.1.1...HEAD\n"
            f"[0.1.1]: {REPOSITORY}/releases/tag/v0.1.1\n",
            "## [Unreleased]\n\n## [0.1.2] - 2026-12-26\n\n## [0.1.1] - 2026-12-22\n\n"
            f"[unreleased]: {REPOSITORY}/compare/v0.1.2...HEAD\n"
            f"[0.1.2]: {REPOSITORY}/compare/v0.1.1...v0.1.2\n"
            f"[0.1.1]: {REPOSITORY}/releases/tag/v0.1.1\n",
        ),
        (
            "## [0.1.0] - Unreleased\n\n- Initial release.\n",
            f"## [0.1.0] - 2026-12-26\n\n- Initial release.\n\n[0.1.0]: {REPOSITORY}/releases/tag/v0.1.0\n",
        ),
        (
            "## [Unreleased]\n\n## [0.1.2] - Unreleased\n\n"
            f"[0.1.2]: {REPOSITORY}/compare/v0.1.1...HEAD\n",
            "## [Unreleased]\n\n## [0.1.2] - 2026-12-26\n\n"
            f"[Unreleased]: {REPOSITORY}/compare/v0.1.2...HEAD\n"
            f"[0.1.2]: {REPOSITORY}/compare/v0.1.1...v0.1.2\n",
        ),
    ],
)
def test_dated_changelog_links(changelog: str, expected: str) -> None:
    assert release.dated_changelog(changelog, "0.1.2" if "0.1.2" in changelog else "0.1.0", "2026-12-26", REPOSITORY) == expected


def test_updates_precommit_and_action_version_pins(tmp_path: Path) -> None:
    checkout = _copy_checkout(tmp_path)
    (checkout / "README.md").write_text(
        "```yaml\n"
        "- repo: https://github.com/koxudaxi/ryjin-pre-commit\n"
        "  rev: v0.2.0\n"
        "  hooks:\n"
        "    - id: ryjin\n"
        "- uses: koxudaxi/ryjin@v0.2.0\n"
        "```\n",
        encoding="utf-8",
    )
    assert release.main(["0.3.0", "--root", str(checkout)]) == 0
    readme = (checkout / "README.md").read_text(encoding="utf-8")
    assert "rev: v0.3.0" in readme
    assert "uses: koxudaxi/ryjin@v0.3.0" in readme
