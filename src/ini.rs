//! The syntax of unit files: sections, `Key=value`, comments, and lines that go
//! on after a backslash. Nothing in a file is an error for the whole file.

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub section: String,
    pub key: String,
    pub value: String,
    pub line: usize,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Parsed {
    pub entries: Vec<Entry>,
    /// Line and what is wrong with it. The line is left out.
    pub problems: Vec<(usize, String)>,
}

pub fn parse(text: &str) -> Parsed {
    let mut parsed = Parsed::default();
    let mut section = String::new();
    let mut pending: Option<(usize, String)> = None;
    for (index, raw) in text.split('\n').enumerate() {
        let number = index + 1;
        let raw = raw.strip_suffix('\r').unwrap_or(raw);
        let trimmed = raw.trim();
        if trimmed.starts_with(['#', ';']) {
            // A comment does not end a line that goes on.
            continue;
        }
        let (start, mut line) = pending.take().unwrap_or((number, String::new()));
        match raw.strip_suffix('\\') {
            Some(part) => {
                line.push_str(part);
                line.push(' ');
                pending = Some((start, line));
            }
            None => {
                line.push_str(raw);
                accept(&mut parsed, &mut section, start, line.trim());
            }
        }
    }
    if let Some((start, line)) = pending {
        accept(&mut parsed, &mut section, start, line.trim());
    }
    parsed
}

fn accept(parsed: &mut Parsed, section: &mut String, number: usize, line: &str) {
    if line.is_empty() {
        return;
    }
    if let Some(rest) = line.strip_prefix('[') {
        match rest.strip_suffix(']') {
            Some(name) if !name.is_empty() => *section = name.to_string(),
            _ => {
                section.clear();
                let text = format!("Invalid section header '{line}'");
                parsed.problems.push((number, text));
            }
        }
        return;
    }
    let Some((key, value)) = line.split_once('=') else {
        let text = "Missing '=', ignoring line.".to_string();
        parsed.problems.push((number, text));
        return;
    };
    if section.is_empty() {
        let text = "Assignment outside of section. Ignoring.".to_string();
        parsed.problems.push((number, text));
        return;
    }
    parsed.entries.push(Entry {
        section: section.clone(),
        key: key.trim_end().to_string(),
        value: value.trim_start().to_string(),
        line: number,
    });
}

/// `yes`, `no` and their other spellings.
pub fn boolean(text: &str) -> Option<bool> {
    match text.to_ascii_lowercase().as_str() {
        "1" | "yes" | "y" | "true" | "t" | "on" => Some(true),
        "0" | "no" | "n" | "false" | "f" | "off" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries(text: &str) -> Vec<(String, String, String)> {
        parse(text)
            .entries
            .into_iter()
            .map(|e| (e.section, e.key, e.value))
            .collect()
    }

    fn entry(section: &str, key: &str, value: &str) -> (String, String, String) {
        (section.into(), key.into(), value.into())
    }

    #[test]
    fn sections_keys_and_comments() {
        let text = "# c\n; c\n[Unit]\nDescription = a, b = c \n\n[Service]\nExecStart=/bin/x\n[Unit]\nAfter=y";
        assert_eq!(
            entries(text),
            [
                entry("Unit", "Description", "a, b = c"),
                entry("Service", "ExecStart", "/bin/x"),
                entry("Unit", "After", "y"),
            ]
        );
    }

    #[test]
    fn a_line_goes_on_past_comments() {
        let text = "[Service]\nExecStart=/bin/x \\\n# not this\n  --one \\\n  --two\nType=simple\\";
        assert_eq!(
            entries(text),
            [
                entry("Service", "ExecStart", "/bin/x    --one    --two"),
                entry("Service", "Type", "simple"),
            ]
        );
    }

    #[test]
    fn a_bad_line_costs_only_itself() {
        let parsed = parse("Early=1\n[Unit\nLost=1\n[Unit]\nnonsense\nAfter=a\r\n");
        assert_eq!(parsed.entries.len(), 1);
        assert_eq!(parsed.entries[0].value, "a");
        let lines: Vec<_> = parsed.problems.iter().map(|(line, _)| *line).collect();
        assert_eq!(lines, [1, 2, 3, 5]);
        assert_eq!(parse(""), Parsed::default());
        assert_eq!(parse("[]").problems.len(), 1);
    }

    #[test]
    fn booleans() {
        assert_eq!(boolean("Yes"), Some(true));
        assert_eq!(boolean("off"), Some(false));
        assert_eq!(boolean("2"), None);
    }
}
