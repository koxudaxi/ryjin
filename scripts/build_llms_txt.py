"""Generate `docs/llms.txt` and `docs/llms-full.txt` from the `zensical.toml` navigation.

See https://llmstxt.org/ for the format. `llms.txt` starts with a quick reference (the commands
and exit codes from `docs/cli-reference.md`) and lists every page of the navigation with a
one-line description. `llms-full.txt` holds the full text of the navigation's pages with relative
links resolved to their published URLs.

Usage:
    python3 scripts/build_llms_txt.py
    python3 scripts/build_llms_txt.py --check  # CI: fail when stale
"""

from __future__ import annotations

import argparse
import posixpath
import re
import tomllib
from pathlib import Path

import generated_files

ROOT = Path(__file__).resolve().parent.parent
DOCS = ROOT / "docs"
LLMS = ROOT / generated_files.LLMS
LLMS_FULL = ROOT / generated_files.LLMS_FULL
CLI_REFERENCE = DOCS / "cli-reference.md"

COMMAND_HEADING = re.compile(r"^## `(ryjin [a-z -]+)`$", re.MULTILINE)
EXIT_CODE = re.compile(r"`(\d)` (.+?)(?=, `\d` |\.$)")
NOT_PROSE = ("!!!", "===", "<", "|", "-", "* ", "#", ">", "[![", "![")
FENCES = ("```", "~~~")
NUMBERED_ITEM = re.compile(r"\d+\. ")
SENTENCE_END = re.compile(r"(?<=[.!?])\s+(?=[A-Z0-9])")
LINK = re.compile(r"\[([^\]]+)]\([^)]+\)")
SCHEME = re.compile(r"^[A-Za-z][A-Za-z0-9+.-]*:")
LINK_TARGET = re.compile(r"(\]\()([^)\s]+)(\))")


def page_url(site: str, path: str) -> str:
    slug = path.removesuffix(".md")
    if slug == "index":
        return f"{site}/"
    slug = slug.removesuffix("/index")
    return f"{site}/{slug}/"


def paragraphs(text: str):
    """Yield prose paragraphs joined into one line, skipping fenced code and non-prose blocks."""
    fence = None
    lines: list[str] = []
    for raw in text.splitlines():
        line = raw.strip()
        if fence:
            if line.startswith(fence):
                fence = None
            continue
        if line.startswith(FENCES):
            fence = line[:3]
        elif (
            line
            and not line.startswith(NOT_PROSE)
            and not NUMBERED_ITEM.match(line)
            and not raw[:1].isspace()
        ):
            lines.append(line)
            continue
        if lines:
            yield " ".join(lines)
            lines = []
    if lines:
        yield " ".join(lines)


def description(text: str) -> str:
    """Return the first prose sentence that does not merely introduce a following block."""
    for paragraph in paragraphs(text):
        parts = LINK.sub(r"\1", paragraph).split("`")
        plain = "".join(p if i % 2 else p.replace("**", "") for i, p in enumerate(parts))
        sentence = SENTENCE_END.split(plain, maxsplit=1)[0]
        if not sentence.endswith(":"):
            return sentence.rstrip(".")
    return ""


def absolute_links(text: str, path: str, site: str, repo: str) -> str:
    """Resolve relative Markdown links against the page's published URL."""

    def resolve(match: re.Match[str]) -> str:
        target = match.group(2)
        if is_external(target):
            return match.group(0)
        ref, hash_, anchor = target.partition("#")
        resolved = posixpath.normpath(posixpath.join(posixpath.dirname(path), ref)) if ref else path
        if resolved.startswith("../"):
            url = f"{repo}/blob/main/{resolved.removeprefix('../')}"
        elif resolved.endswith(".md"):
            url = page_url(site, resolved)
        else:
            url = f"{site}/{resolved}"
        return f"{match.group(1)}{url}{hash_}{anchor}{match.group(3)}"

    out = []
    fence = None
    for line in text.splitlines(keepends=True):
        stripped = line.strip()
        if fence:
            fence = None if stripped.startswith(fence) else fence
        elif stripped.startswith(FENCES):
            fence = stripped[:3]
        else:
            line = LINK_TARGET.sub(resolve, line)
        out.append(line)
    return "".join(out)


def title(text: str, fallback: str) -> str:
    for line in text.splitlines():
        if line.startswith("# "):
            return line[2:].strip()
    return fallback


def is_external(target: str) -> bool:
    return bool(SCHEME.match(target))


def walk(nav: list, section: str, out: list[tuple[str, str, str]]) -> None:
    """Flatten `zensical.toml` nav into `(section, title, target)` tuples."""
    for item in nav:
        entries = item.items() if isinstance(item, dict) else [("", item)]
        for name, value in entries:
            if isinstance(value, str):
                out.append((section, name, value))
            else:
                walk(value, name, out)


def sections(text: str, heading: re.Pattern[str]) -> list[tuple[str, str]]:
    found = list(heading.finditer(text))
    out = []
    for m in found:
        level = m.group(0).split(" ", 1)[0]
        rest = text[m.end() :]
        end = re.search(rf"^#{{1,{len(level)}}} ", rest, re.MULTILINE)
        out.append((m.group(1), rest[: end.start()] if end else rest))
    return out


def escape_cells(text: str) -> str:
    return text.replace("|", "\\|")


def table(header: tuple[str, str], rows: list[tuple[str, str]]) -> list[str]:
    return [
        f"| {header[0]} | {header[1]} |",
        "| --- | --- |",
        *(f"| {a} | {escape_cells(b)} |" for a, b in rows),
    ]


def quick_reference() -> list[str]:
    """Build the command and exit-code quick reference from `docs/cli-reference.md`."""
    cli = CLI_REFERENCE.read_text(encoding="utf-8")
    commands = sections(cli, COMMAND_HEADING)
    rows = []
    for name, section in commands:
        summary = description(section)
        rows.append((f"`{name}`", summary))
    exit_lines = []
    for line in cli.splitlines():
        if line.startswith("Exit codes: `"):
            joined = line
            break
    else:
        raise SystemExit(f"{CLI_REFERENCE.relative_to(ROOT)}: missing `Exit codes:` summary")
    idx = cli.splitlines().index(joined)
    for extra in cli.splitlines()[idx + 1 :]:
        if not extra.strip():
            break
        joined += " " + extra.strip()
    exit_lines = [(f"`{code}`", meaning) for code, meaning in EXIT_CODE.findall(joined)]
    return [
        "## Quick reference",
        "",
        *table(("Command", "What it does"), rows),
        "",
        *table(("Exit code", "Meaning"), exit_lines),
    ]


def build() -> tuple[str, str]:
    project = tomllib.loads((ROOT / "zensical.toml").read_text(encoding="utf-8"))["project"]
    site = project["site_url"].rstrip("/")
    repo = project["repo_url"].rstrip("/")
    pages: list[tuple[str, str, str]] = []
    walk(project["nav"], "Docs", pages)

    head = [f"# {project['site_name']}", "", f"> {project['site_description']}", ""]
    full = list(head)
    nav_sections: dict[str, list[str]] = {}
    for section, name, path in pages:
        entries = nav_sections.setdefault(section, [])
        if is_external(path):
            entries.append(f"- [{name or path}]({path})")
            continue
        text = (DOCS / path).read_text(encoding="utf-8")
        page_title = name or title(text, path)
        desc = description(text.split("\n", 1)[1] if text.startswith("# ") else text)
        entries.append(f"- [{page_title}]({page_url(site, path)}): {desc}")
        body = absolute_links(text.strip(), path, site, repo)
        full += ["", "---", "", f"Source: {page_url(site, path)}", "", body, ""]
    index = [*head, *quick_reference()]
    for section, entries in nav_sections.items():
        index += ["", f"## {section}", "", *entries]
    return "\n".join(index).strip() + "\n", "\n".join(full).strip() + "\n"


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--check", action="store_true", help="fail if the files are stale")
    args = parser.parse_args()
    llms, full = build()
    files = {LLMS: llms, LLMS_FULL: full}
    generated_files.require_listed(ROOT, files)
    stale = [p for p, t in files.items() if not p.exists() or p.read_text(encoding="utf-8") != t]
    if args.check:
        if stale:
            print("llms.txt is out of date; run `python3 scripts/build_llms_txt.py`:")
            for p in stale:
                print(f"  {p.relative_to(ROOT)}")
            return 1
        print("llms.txt and llms-full.txt are up to date.")
        return 0
    for p, t in files.items():
        p.write_text(t, encoding="utf-8", newline="\n")
    print(f"Wrote {', '.join(str(p.relative_to(ROOT)) for p in files)}.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
