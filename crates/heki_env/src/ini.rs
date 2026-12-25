//! The sections of an ini file, as the tool that owns the file reads them: pytest through
//! `iniconfig`, others through `configparser` of the standard library. The two differ in where a
//! header may stand and in which lines continue a value.

/// The keys of a section in their order, each with the lines of its value.
pub type Options = Vec<(String, Vec<String>)>;

/// A section `configparser` reads, with the keys of `[DEFAULT]` it does not set itself.
#[derive(Debug, PartialEq, Eq)]
pub struct Section {
    pub name: String,
    options: Options,
}

impl Section {
    /// The options as `configparser` gives them: `%(key)s` stands for the value of that key, and
    /// `%%` for a `%`. Another `%` is an error, raised only for a section somebody reads.
    pub fn interpolated(&self) -> Result<Options, String> {
        let value = |(key, lines): &(String, Vec<String>)| {
            // `configparser` follows ten values naming one another.
            let value = self.interpolate(&lines.join("\n"), 10).ok_or_else(|| {
                let section = &self.name;
                format!("in [{section}], a `%` in the value of `{key}` names no key")
            })?;
            Ok((key.clone(), value.split('\n').map(str::to_owned).collect()))
        };
        self.options.iter().map(value).collect()
    }

    fn interpolate(&self, value: &str, depth: usize) -> Option<String> {
        let Some((before, after)) = value.split_once('%') else {
            return Some(value.to_owned());
        };
        let (filled, rest) = match after.strip_prefix('%') {
            Some(rest) => ("%".to_owned(), rest),
            None => {
                let (key, rest) = after.strip_prefix('(')?.split_once(")s")?;
                let key = key.to_lowercase();
                let (_, lines) = self.options.iter().find(|(known, _)| *known == key)?;
                let filled = self.interpolate(&lines.join("\n"), depth.checked_sub(1)?)?;
                (filled, rest)
            }
        };
        Some(before.to_owned() + &filled + &self.interpolate(rest, depth)?)
    }
}

/// Why `configparser` does not read a file, and the line it stops at.
#[derive(Debug, PartialEq, Eq)]
pub struct IniFault {
    pub line: u32,
    pub why: String,
}

fn is_comment(line: &str) -> bool {
    line.starts_with(['#', ';'])
}

/// The section `section` of an ini file as iniconfig reads it.
pub(crate) fn iniconfig_section(text: &str, section: &str) -> Option<Options> {
    let mut found = None::<Options>;
    let mut inside = false;
    for line in text.lines() {
        let trimmed = line.trim();
        // iniconfig reads a header only at column zero and cuts it at the first `#` or `;`, so
        // `[pytest] # note` is one and an indented `[ab]` continues the value above it.
        if line.starts_with('[') {
            let header = (line.split(['#', ';']).next()).map_or("", str::trim_end);
            if let Some(name) = header.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
                inside = name == section;
                if inside {
                    found.get_or_insert_default();
                }
                continue;
            }
        }
        let Some(entries) = found.as_mut().filter(|_| inside) else {
            continue;
        };
        if is_comment(trimmed) || trimmed.is_empty() {
            continue;
        }
        let continues = line.starts_with([' ', '\t', '[']);
        if let Some((_, lines)) = entries.last_mut().filter(|_| continues) {
            lines.push(trimmed.to_owned());
            continue;
        }
        let (key, value) = trimmed.split_once(['=', ':']).unwrap_or((trimmed, ""));
        entries.push((key.trim().to_owned(), vec![value.trim().to_owned()]));
    }
    found
}

/// Every section of an ini file as `configparser.ConfigParser()` reads it, without the blank
/// lines inside a value. A line continues the value above it when it is
/// indented deeper than the line its key is on, so a header or a key may be indented too.
pub fn configparser_sections(text: &str) -> Result<Vec<Section>, IniFault> {
    let mut sections: Vec<Section> = Vec::new();
    let mut key_indent = None;
    for (line, at) in text.lines().zip(1..) {
        let trimmed = line.trim();
        if trimmed.is_empty() || is_comment(trimmed) {
            continue;
        }
        let fault = |why: String| IniFault { line: at, why };
        let indent = line.chars().take_while(|c| c.is_whitespace()).count();
        if key_indent.is_some_and(|key| indent > key)
            && let Some((_, lines)) = sections.last_mut().and_then(|s| s.options.last_mut())
        {
            lines.push(trimmed.to_owned());
            continue;
        }
        if let Some(name) = header(trimmed) {
            if sections.iter().any(|s| s.name == name) {
                return Err(fault(format!("the section `{name}` is there twice")));
            }
            sections.push(Section {
                name: name.to_owned(),
                options: Vec::new(),
            });
            key_indent = None;
            continue;
        }
        let Some(section) = sections.last_mut() else {
            return Err(fault("the line is in no section".to_owned()));
        };
        let option = trimmed.split_once(['=', ':']);
        let Some((key, value)) = option.filter(|(key, _)| !key.is_empty()) else {
            return Err(fault("the line is no `key = value`".to_owned()));
        };
        let key = key.trim().to_lowercase();
        if section.options.iter().any(|(known, _)| *known == key) {
            return Err(fault(format!("the key `{key}` is there twice")));
        }
        section.options.push((key, vec![value.trim().to_owned()]));
        key_indent = Some(indent);
    }
    if let Some(at) = sections.iter().position(|s| s.name == "DEFAULT") {
        for (key, lines) in sections.remove(at).options {
            for section in &mut sections {
                if section.options.iter().all(|(set, _)| *set != key) {
                    section.options.push((key.clone(), lines.clone()));
                }
            }
        }
    }
    Ok(sections)
}

/// The name in the section header `line` starts with, up to the last `]`.
fn header(line: &str) -> Option<&str> {
    let (name, _) = line.strip_prefix('[')?.rsplit_once(']')?;
    (!name.is_empty()).then_some(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> Result<Vec<(String, Options)>, (u32, String)> {
        configparser_sections(text)
            .map(|sections| {
                (sections.into_iter())
                    .map(|s| (s.name, s.options))
                    .collect()
            })
            .map_err(|fault| (fault.line, fault.why))
    }

    fn option(key: &str, lines: &[&str]) -> (String, Vec<String>) {
        (
            key.to_owned(),
            lines.iter().map(|l| (*l).to_owned()).collect(),
        )
    }

    #[test]
    fn configparser_reads_values_over_several_lines() {
        let text = "\
# a file comment
[importlinter]
Root_Package = app

[importlinter:contract:one]
name: One: two
modules =
    app.a

    # a comment between the lines
    app.b
  empty =
[ab]
  indented = 1
    2
  [third]
";
        assert_eq!(
            read(text),
            Ok(vec![
                (
                    "importlinter".to_owned(),
                    vec![option("root_package", &["app"])]
                ),
                (
                    "importlinter:contract:one".to_owned(),
                    vec![
                        option("name", &["One: two"]),
                        option("modules", &["", "app.a", "app.b", "empty ="]),
                    ]
                ),
                ("ab".to_owned(), vec![option("indented", &["1", "2"])]),
                ("third".to_owned(), vec![]),
            ])
        );
    }

    #[test]
    fn configparser_names_the_line_it_stops_at() {
        for (text, line, why) in [
            ("key = 1\n", 1, "the line is in no section"),
            ("[a]\n\nword\n", 3, "the line is no `key = value`"),
            ("[a]\n= 1\n", 2, "the line is no `key = value`"),
            ("[a]\n[]\n", 2, "the line is no `key = value`"),
            ("[a]\n[b]\n[a]\n", 3, "the section `a` is there twice"),
            ("[a]\nk = 1\nK = 2\n", 3, "the key `k` is there twice"),
        ] {
            assert_eq!(read(text), Err((line, why.to_owned())), "{text}");
        }
    }
}
