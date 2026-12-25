//! What the regular expression engines a Python program hands a pattern to make of it, decided
//! without running them.

/// Why the Rust `regex` crate (1.10 and later: every `pydantic-core` since 2.14.1, pydantic 2.5)
/// refuses `pattern`, in the crate's own words, or `None` when it compiles the pattern's syntax.
/// `pydantic-core` builds its default engine with `Regex::new`, whose parser settings are
/// `regex-syntax`'s defaults; every release of `regex-syntax` 0.8 gives the same verdict, and
/// each older crate refuses a superset. The compiled program's size limit is not checked here.
pub fn rust_regex_refusal(pattern: &str) -> Option<String> {
    let error = regex_syntax::Parser::new().parse(pattern).err()?;
    let text = error.to_string();
    let reason = text.lines().find_map(|l| l.strip_prefix("error: "));
    Some(reason.unwrap_or(&text).to_owned())
}

#[cfg(test)]
mod tests {
    use super::rust_regex_refusal;

    #[test]
    fn rust_regex_refuses_what_pydantic_core_refuses() {
        for accepted in [
            r"^\p{L}+$",
            r"^(?P<year>\d{4})$",
            r"(?<year>\d{4})",
            r"^[a-z]+\z",
        ] {
            assert_eq!(rust_regex_refusal(accepted), None, "{accepted}");
        }
        for (refused, reason) in [
            (
                r"^(?!draft-)",
                "look-around, including look-ahead and look-behind, is not supported",
            ),
            (r"^(\w)\1$", "backreferences are not supported"),
            (r"\y", "unrecognized escape sequence"),
            (r"(a", "unclosed group"),
        ] {
            assert_eq!(
                rust_regex_refusal(refused).as_deref(),
                Some(reason),
                "{refused}"
            );
        }
    }
}
