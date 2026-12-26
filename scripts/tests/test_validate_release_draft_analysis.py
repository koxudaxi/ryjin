"""Regression tests for scripts/validate_release_draft_analysis.py."""

from __future__ import annotations

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import validate_release_draft_analysis as mod  # noqa: E402


def test_validate_content_format_allows_spaces_and_equals_in_leading_backticks() -> None:
    analysis = mod.Analysis(
        has_breaking_changes=True,
        breaking_changes_content=(
            "### Coverage and Filtering Changes\n"
            "* `branch = true` - Enables native branch coverage (#10)\n"
            "* `ryjin plan` - Reports resolved backend names (#10)"
        ),
        experimental_changes_content="",
        reasoning="Summarized the breaking change bullets from the pull request diff.",
    )
    mod.validate_content_format(analysis, pr_number=10)
