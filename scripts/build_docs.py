"""Check ryjin documentation consistency, language cleanliness, and navigation links.

Checks performed by `--check`:
- Every non-external page listed in `zensical.toml` `nav` exists under `docs/`.
- `docs/index.md` matches `README.md` (heading, banner asset path and width, link/button line, and
  prose/links converted between site URLs and relative documentation pages).
- Tracked text files contain zero CJK characters.
- Tracked text files contain zero forbidden planning/artifact references.

Usage:
    python3 scripts/build_docs.py --check
"""

from __future__ import annotations

import argparse
import re
import subprocess
import sys
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DOCS = ROOT / "docs"
README = ROOT / "README.md"
HOME_PAGE = DOCS / "index.md"
ZENSICAL_TOML = ROOT / "zensical.toml"

README_BANNER_URL = "https://raw.githubusercontent.com/koxudaxi/ryjin/main/docs/assets/"
README_ASSET_ATTR = re.compile(r'((?:src|srcset)=")docs/assets/')
README_LINK_LINES = re.compile(r"^📚 \[Documentation\]\(https://ryjin\.koxudaxi\.dev/\).*\n\n\[!\[.*\n", re.MULTILINE)
HOME_BUTTONS = (
    '<p><a class="md-button md-button--primary" href="getting-started/">Getting Started</a> '
    '<a class="md-button" href="debugging/">Debugging</a> '
    '<a class="md-button" href="coding-agents/">Coding Agents</a> '
    '<a class="md-button" href="cli-reference/">CLI Reference</a></p>\n'
)
SITE_PAGE_LINK = re.compile(
    r"https://ryjin\.koxudaxi\.dev/(?P<path>[\w-]+(?:/[\w-]+)*)/(?P<anchor>#[\w-]*)?"
)
SCHEME = re.compile(r"^[A-Za-z][A-Za-z0-9+.-]*:")
CJK_RE = re.compile(r"[\u3040-\u30ff\u3400-\u4dbf\u4e00-\u9fff\uf900-\ufaff\uff66-\uff9f]")
CJK_ALLOWED: dict[str, str] = {
    "README.md": "\u96f7\u795e",
    "docs/index.md": "\u96f7\u795e",
    "docs/architecture.md": "\u96f7\u795e",
    "docs/llms.txt": "\u96f7\u795e",
    "docs/llms-full.txt": "\u96f7\u795e",
    "crates/ryjin/src/main.rs": "\u96f7\u795e",
}

# Constructed dynamically so this checker does not match itself.
FORBIDDEN_PATTERNS: tuple[tuple[str, re.Pattern[str]], ...] = (
    ("planning doc reference", re.compile(r"\bR" + r"FC\b|" + r"R" + r"FC_")),
    ("internal task label", re.compile(r"\bP" + r"R-[1-5]\b")),
    ("removed artifact path", re.compile("bench" + "marks/")),
    ("disallowed commit trailer", re.compile("Co-Authored-" + "By:")),
    (
        "internal codename",
        re.compile(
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
        ),
    ),
)

TEXT_SKIP_SUFFIXES = frozenset({".png", ".jpg", ".jpeg", ".gif", ".ico", ".webp", ".woff", ".woff2", ".pdf"})


def walk_nav(nav: list, out: list[str]) -> None:
    for item in nav:
        entries = item.items() if isinstance(item, dict) else [("", item)]
        for _, value in entries:
            if isinstance(value, str):
                out.append(value)
            else:
                walk_nav(value, out)


def expected_home_page(readme: str, docs: Path) -> str:
    text, count = README_LINK_LINES.subn(lambda _: HOME_BUTTONS, readme)
    if count != 1:
        raise ValueError("README.md: expected one documentation link line followed by one badge line")

    def page_link(match: re.Match[str]) -> str:
        path = match["path"]
        for candidate in (f"{path}.md", f"{path}/index.md"):
            if (docs / candidate).is_file():
                return candidate + (match["anchor"] or "")
        return match[0]

    rewritten = README_ASSET_ATTR.sub(r"\1assets/", text.replace(README_BANNER_URL, "assets/"))
    return SITE_PAGE_LINK.sub(page_link, rewritten)


def tracked_files(root: Path) -> list[Path]:
    result = subprocess.run(
        ["git", "ls-files", "-z"],
        cwd=root,
        capture_output=True,
        check=False,
    )
    if result.returncode != 0:
        raise RuntimeError(f"git ls-files failed: {result.stderr.decode('utf-8', 'replace')}")
    paths = [root / p for p in result.stdout.decode("utf-8", "surrogateescape").split("\0") if p]
    return [p for p in paths if p.is_file()]


def check_nav(root: Path) -> list[str]:
    cfg = tomllib.loads((root / "zensical.toml").read_text(encoding="utf-8"))
    pages: list[str] = []
    walk_nav(cfg["project"]["nav"], pages)
    errors = []
    for page in pages:
        if SCHEME.match(page):
            continue
        target = root / "docs" / page
        if not target.is_file():
            errors.append(f"zensical.toml nav page missing: docs/{page}")
    return errors


def check_home_consistency(root: Path) -> list[str]:
    readme_text = (root / "README.md").read_text(encoding="utf-8")
    home_text = (root / "docs" / "index.md").read_text(encoding="utf-8")
    errors = []
    if not readme_text.startswith("# ryjin\n"):
        errors.append("README.md must start with `# ryjin`")
    if not home_text.startswith("# ryjin\n"):
        errors.append("docs/index.md must start with `# ryjin`")
    if 'src="https://raw.githubusercontent.com/koxudaxi/ryjin/main/docs/assets/ryjin-banner.png" alt="The ryjin banner' not in readme_text:
        errors.append("README.md must embed absolute raw.githubusercontent.com ryjin-banner.png")
    if 'width="480"' not in readme_text:
        errors.append('README.md banner must set width="480"')
    if 'srcset="https://raw.githubusercontent.com/koxudaxi/ryjin/main/docs/assets/benchmark-dark.svg"' not in readme_text:
        errors.append("README.md must embed absolute raw.githubusercontent.com benchmark-dark.svg")
    if 'src="https://raw.githubusercontent.com/koxudaxi/ryjin/main/docs/assets/benchmark-light.svg"' not in readme_text:
        errors.append("README.md must embed absolute raw.githubusercontent.com benchmark-light.svg")
    if 'src="assets/ryjin-banner.png"' not in home_text or 'width="480"' not in home_text:
        errors.append('docs/index.md must embed relative assets/ryjin-banner.png with width="480"')
    if 'srcset="assets/benchmark-dark.svg"' not in home_text:
        errors.append("docs/index.md must embed relative assets/benchmark-dark.svg")
    if 'src="assets/benchmark-light.svg"' not in home_text:
        errors.append("docs/index.md must embed relative assets/benchmark-light.svg")
    for asset in ("ryjin-banner.png", "benchmark-light.svg", "benchmark-dark.svg"):
        if not (root / "docs" / "assets" / asset).is_file():
            errors.append(f"docs/assets/{asset} is missing")
    try:
        expected = expected_home_page(readme_text, root / "docs")
    except ValueError as exc:
        errors.append(str(exc))
        return errors
    if home_text != expected:
        errors.append("docs/index.md does not match README.md after banner and link conversion")
    return errors


def check_tracked_text_files(root: Path) -> list[str]:
    errors = []
    for path in tracked_files(root):
        if path.suffix.lower() in TEXT_SKIP_SUFFIXES:
            continue
        try:
            text = path.read_text(encoding="utf-8")
        except UnicodeDecodeError:
            continue
        rel = path.relative_to(root).as_posix()
        allowed = CJK_ALLOWED.get(rel)
        for line_no, line in enumerate(text.splitlines(), 1):
            checked_line = line.replace(allowed, "") if allowed else line
            if CJK_RE.search(checked_line):
                errors.append(f"{rel}:{line_no}: contains non-English CJK characters")
                break
        for label, pattern in FORBIDDEN_PATTERNS:
            if m := pattern.search(text):
                line_no = text.count("\n", 0, m.start()) + 1
                errors.append(f"{rel}:{line_no}: contains forbidden {label} ({m.group(0)!r})")
    return errors


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--check", action="store_true", help="verify docs and text invariants")
    parser.add_argument("--root", type=Path, default=ROOT, help="repository root directory")
    args = parser.parse_args(argv)
    root = args.root.resolve()

    if not args.check:
        readme_text = (root / "README.md").read_text(encoding="utf-8")
        home_text = expected_home_page(readme_text, root / "docs")
        (root / "docs" / "index.md").write_text(home_text, encoding="utf-8", newline="\n")
        print("Wrote docs/index.md from README.md.")
        return 0

    errors = [
        *check_nav(root),
        *check_home_consistency(root),
        *check_tracked_text_files(root),
    ]
    if errors:
        print("Documentation check failed:", file=sys.stderr)
        for err in errors:
            print(f"  {err}", file=sys.stderr)
        return 1
    print("Documentation checks passed (nav, index/README parity, English-only, clean refs).")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
