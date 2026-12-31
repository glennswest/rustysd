//! Splitting values into words with systemd's quotes and escapes, and putting
//! environment variables into command lines.

use std::collections::BTreeMap;

pub type Environment = BTreeMap<String, String>;

/// None if a quote is not closed or an escape is unknown.
pub fn split(text: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut chars = text.chars().peekable();
    loop {
        while chars.next_if(|c| c.is_whitespace()).is_some() {}
        if chars.peek().is_none() {
            return Some(words);
        }
        let mut word: Vec<u8> = Vec::new();
        let mut quote: Option<char> = None;
        while let Some(c) = chars.next_if(|c| quote.is_some() || !c.is_whitespace()) {
            match (c, quote) {
                ('\\', _) => escape(&mut chars, &mut word)?,
                (c, Some(q)) if c == q => quote = None,
                ('"' | '\'', None) => quote = Some(c),
                (c, _) => word.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
            }
        }
        if quote.is_some() {
            return None;
        }
        words.push(String::from_utf8_lossy(&word).into_owned());
    }
}

fn number(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    start: u32,
    count: usize,
    radix: u32,
) -> Option<u32> {
    let mut value = start;
    for _ in 0..count {
        value = value
            .checked_mul(radix)?
            .checked_add(chars.next()?.to_digit(radix)?)?;
    }
    Some(value)
}

fn escape(chars: &mut std::iter::Peekable<std::str::Chars<'_>>, word: &mut Vec<u8>) -> Option<()> {
    let byte = match chars.next()? {
        'a' => 7,
        'b' => 8,
        'f' => 12,
        'n' => b'\n',
        'r' => b'\r',
        't' => b'\t',
        'v' => 11,
        '\\' => b'\\',
        '"' => b'"',
        '\'' => b'\'',
        's' => b' ',
        // `\;` is a semicolon that ends no command; `commands` takes the mark off.
        ';' => {
            word.extend_from_slice(b"\\;");
            return Some(());
        }
        'x' => u8::try_from(number(chars, 0, 2, 16)?).ok()?,
        c @ '0'..='7' => u8::try_from(number(chars, c.to_digit(8)?, 2, 8)?).ok()?,
        c @ ('u' | 'U') => {
            let digits = if c == 'u' { 4 } else { 8 };
            let code = char::from_u32(number(chars, 0, digits, 16)?)?;
            word.extend_from_slice(code.encode_utf8(&mut [0; 4]).as_bytes());
            return Some(());
        }
        _ => return None,
    };
    (byte != 0).then(|| word.push(byte))
}

/// The escapes of a text without quotes. None if one is unknown.
pub fn unescape(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => escape(&mut chars, &mut out)?,
            c => out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
        }
    }
    Some(out)
}

/// The commands of one `ExecStart=` line, which a lone `;` separates.
pub fn commands(text: &str) -> Option<Vec<Vec<String>>> {
    let mut list = vec![Vec::new()];
    for word in split(text)? {
        match word.as_str() {
            ";" => list.push(Vec::new()),
            "\\;" => list.last_mut()?.push(";".to_string()),
            _ => list.last_mut()?.push(word),
        }
    }
    list.retain(|command| !command.is_empty());
    Some(list)
}

/// A name that a variable can have.
pub fn is_variable(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// `$NAME` as a word of its own is split into words, `${NAME}` is put in as it
/// is, and `$$` is a dollar.
pub fn expand(arguments: &[String], environment: &Environment) -> Vec<String> {
    let mut out = Vec::new();
    for argument in arguments {
        if let Some(name) = argument.strip_prefix('$').filter(|name| is_variable(name)) {
            let value = environment.get(name).map_or("", String::as_str);
            // A value with a quote that is not closed is split at its spaces.
            let words = split(value)
                .unwrap_or_else(|| value.split_whitespace().map(String::from).collect());
            out.extend(words);
        } else {
            out.push(insert(argument, environment));
        }
    }
    out
}

/// `${NAME}` and `$$` within a text.
fn insert(text: &str, environment: &Environment) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some((before, after)) = rest.split_once('$') {
        out.push_str(before);
        if let Some(after) = after.strip_prefix('$') {
            out.push('$');
            rest = after;
            continue;
        }
        let name = after
            .strip_prefix('{')
            .and_then(|inner| inner.split_once('}'))
            .filter(|(name, _)| is_variable(name));
        match name {
            Some((name, after)) => {
                out.push_str(environment.get(name).map_or("", String::as_str));
                rest = after;
            }
            None => {
                out.push('$');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// `NAME=value`.
pub fn assignment(word: &str) -> Option<(String, String)> {
    let (name, value) = word.split_once('=')?;
    is_variable(name).then(|| (name.to_string(), value.to_string()))
}

/// An `EnvironmentFile=`: assignments as a shell has them, without expansion.
pub fn environment_file(text: &str) -> Vec<(String, String)> {
    let mut list = Vec::new();
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        let line = line.trim_start();
        if line.is_empty() || line.starts_with(['#', ';']) {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((name, value)) = line.split_once('=') else {
            continue;
        };
        let name = name.trim();
        let mut value = value.trim_start().to_string();
        let mut parsed = file_value(&value);
        // A quote or a backslash at the end takes the next line as well.
        while parsed.is_none() {
            let Some(next) = lines.next() else {
                break;
            };
            value.push('\n');
            value.push_str(next);
            parsed = file_value(&value);
        }
        if is_variable(name) {
            list.push((name.to_string(), parsed.unwrap_or(value)));
        }
    }
    list
}

/// None if the value goes on in the next line.
fn file_value(text: &str) -> Option<String> {
    let mut out = String::new();
    // Spaces at the end count only within quotes.
    let mut keep = 0;
    let mut quote: Option<char> = None;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match (c, quote) {
            ('\'', Some('\'')) | ('"', Some('"')) => {
                quote = None;
                keep = out.len();
            }
            ('\'' | '"', None) => quote = Some(c),
            (c, Some('\'')) => out.push(c),
            ('\\', _) => {
                match chars.next()? {
                    '\n' => {}
                    c @ ('"' | '\\' | '`' | '$') => out.push(c),
                    c if quote.is_some() => {
                        out.push('\\');
                        out.push(c);
                    }
                    c => out.push(c),
                }
                keep = out.len();
            }
            (c, _) => {
                out.push(c);
                if !c.is_whitespace() {
                    keep = out.len();
                }
            }
        }
    }
    if quote.is_some() {
        return None;
    }
    out.truncate(keep);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn environment(list: &[(&str, &str)]) -> Environment {
        list.iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn words_quotes_and_escapes() {
        assert_eq!(split("a  'b c' \"d e\"").unwrap(), ["a", "b c", "d e"]);
        assert_eq!(split("a'b'c ''").unwrap(), ["abc", ""]);
        assert_eq!(split(r"\x41\102\u00e9\s\t").unwrap(), ["ABé \t"]);
        assert_eq!(split(" ").unwrap(), Vec::<String>::new());
        for bad in [
            "'a", "\"a", r"\q", r"\x4", "\\", r"\x00", r"\777", r"\uD800",
        ] {
            assert_eq!(split(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_semicolon_separates_commands() {
        let list = commands(r"/bin/a 1 ; /bin/b \; c;d ;").unwrap();
        assert_eq!(list, [vec!["/bin/a", "1"], vec!["/bin/b", ";", "c;d"]]);
        assert!(commands("").unwrap().is_empty());
    }

    #[test]
    fn variables_as_in_the_manual() {
        let env = environment(&[("ONE", "one"), ("TWO", "two two")]);
        let arguments: Vec<String> = [
            "$ONE", "$TWO", "${TWO}", "x${ONE}y", "$$ONE", "$NO", "${NO}", "a$ONE", "${",
        ]
        .map(String::from)
        .to_vec();
        assert_eq!(
            expand(&arguments, &env),
            ["one", "two", "two", "two two", "xoney", "$ONE", "", "a$ONE", "${"]
        );
    }

    #[test]
    fn the_option_line_of_fedoras_sshd() {
        let list = commands(
            r#"/usr/sbin/sshd -i $OPTIONS -o "AuthorizedKeysFile ${CREDENTIALS_DIRECTORY}/ssh.keys .ssh/authorized_keys""#,
        )
        .unwrap();
        let expanded = expand(&list[0], &environment(&[("OPTIONS", "")]));
        assert_eq!(
            expanded,
            [
                "/usr/sbin/sshd",
                "-i",
                "-o",
                "AuthorizedKeysFile /ssh.keys .ssh/authorized_keys"
            ]
        );
    }

    #[test]
    fn environment_files() {
        let text = "# c\nA=1\nexport B = 'two words' \nC=\"x\\\"y\\$z\" # tail\nD=a\\\nb\nE=\"l1\nl2\"\nbad line\n1X=no\nF=\n";
        let list = environment_file(text);
        assert_eq!(
            list,
            [
                ("A", "1"),
                ("B", "two words"),
                ("C", "x\"y$z # tail"),
                ("D", "ab"),
                ("E", "l1\nl2"),
                ("F", ""),
            ]
            .map(|(k, v)| (k.to_string(), v.to_string()))
        );
        assert_eq!(environment_file("A='x").len(), 1);
    }
}
