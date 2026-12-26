//! Idempotent project onboarding (`ryjin init`) generating coding-agent rules.

use anyhow::Result;
use std::path::{Path, PathBuf};

const MARKER_START: &str = "<!-- ryjin:start -->";
const MARKER_END: &str = "<!-- ryjin:end -->";

const AGENTS_SECTION: &str = "\
<!-- ryjin:start -->
## Testing with ryjin

- Run targeted failures with compact JSONL and local variables:
  `ryjin --llm --locals path/to/test_file.py`
- Verify new or regression tests fail against project code before editing implementation:
  `ryjin --expect-red --llm path/to/test_file.py` (proceed only when `red_status` is `valid_red` and exit code is `0`).
- Iterate quickly on edits by running only affected tests:
  `ryjin --affected --llm`
- Inspect live runtime values without adding debug prints:
  `ryjin --probe path/to/module.py:42 --vars x,y --llm path/to/test_file.py`
- Run the full test suite as the merge gate before completing work:
  `ryjin --llm`
<!-- ryjin:end -->
";

const CLAUDE_SKILL_CONTENT: &str = "\
---
name: ryjin
description: Fast Python pytest and unittest workflows with ryjin (`--llm --locals`, `--expect-red`, `--affected`, `--probe`).
---

# ryjin Testing Workflow

Use `ryjin` as the default test runner for Python test suites in this repository:

1. **Failure diagnosis**: run `ryjin --llm --locals <test_path>` to get compact JSONL events with failing local variables.
2. **Red-first TDD verification**: run `ryjin --expect-red --llm <test_path>` before editing implementation code; proceed only when `red_status` is `valid_red` (exit `0`).
3. **Fast iteration**: run `ryjin --affected --llm` after edits to execute only tests affected by modified files.
4. **Live variable inspection**: use `ryjin --probe <file:line> --vars <names> --llm <test_path>` instead of inserting temporary print statements.
5. **Merge gate**: always run the full suite (`ryjin --llm` or `ryjin`) and confirm zero failures before finalizing changes.
";

fn upsert_marked_section(existing: &str, section: &str) -> String {
    if let Some(start) = existing.find(MARKER_START)
        && let Some(end_rel) = existing[start..].find(MARKER_END)
    {
        let end = start + end_rel + MARKER_END.len();
        let after = existing[end..]
            .strip_prefix('\n')
            .unwrap_or(&existing[end..]);
        let mut out = String::with_capacity(existing.len() + section.len());
        out.push_str(&existing[..start]);
        out.push_str(section);
        if !after.is_empty() {
            out.push_str(after);
        }
        return out;
    }
    if existing.trim().is_empty() {
        return section.to_string();
    }
    let mut out = existing.trim_end_matches('\n').to_string();
    out.push_str("\n\n");
    out.push_str(section);
    out
}

/// Generate or idempotently update `AGENTS.md` and/or `.claude/skills/ryjin/SKILL.md`.
pub fn run_init(root: &Path, agents: bool, claude: bool, codex: bool) -> Result<Vec<PathBuf>> {
    let write_agents = agents || codex || (!agents && !claude && !codex);
    let mut written = Vec::new();

    if write_agents {
        let agents_path = root.join("AGENTS.md");
        let existing = std::fs::read_to_string(&agents_path).unwrap_or_default();
        let updated = upsert_marked_section(&existing, AGENTS_SECTION);
        std::fs::write(&agents_path, updated)?;
        written.push(agents_path);
    }

    if claude {
        let skill_path = root
            .join(".claude")
            .join("skills")
            .join("ryjin")
            .join("SKILL.md");
        if let Some(parent) = skill_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&skill_path, CLAUDE_SKILL_CONTENT)?;
        written.push(skill_path);
    }

    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_init_is_idempotent_and_preserves_existing_agents_content() {
        let root = std::env::temp_dir().join(format!("ryjin_init_unit_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        std::fs::write(
            root.join("AGENTS.md"),
            "# Project Rules\n\nKeep code clean.\n",
        )
        .unwrap();
        let first = run_init(&root, true, true, false).unwrap();
        assert_eq!(first.len(), 2);
        let content1 = std::fs::read_to_string(root.join("AGENTS.md")).unwrap();
        assert!(content1.contains("# Project Rules"));
        assert!(content1.contains("--llm --locals"));
        assert!(content1.contains("--expect-red"));
        assert!(content1.contains("--affected"));
        assert!(content1.contains("--probe"));
        assert!(content1.contains("merge gate"));

        let second = run_init(&root, true, true, false).unwrap();
        assert_eq!(second.len(), 2);
        let content2 = std::fs::read_to_string(root.join("AGENTS.md")).unwrap();
        assert_eq!(content1, content2);
        assert_eq!(content2.matches(MARKER_START).count(), 1);
        assert_eq!(content2.matches(MARKER_END).count(), 1);

        let skill = std::fs::read_to_string(root.join(".claude/skills/ryjin/SKILL.md")).unwrap();
        assert!(skill.contains("--expect-red"));
        assert!(skill.contains("--affected"));
        assert!(skill.contains("--probe"));

        let _ = std::fs::remove_dir_all(&root);
    }
}
