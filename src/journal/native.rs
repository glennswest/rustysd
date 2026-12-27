//! The protocol of `/run/systemd/journal/socket`, by which `sd_journal_send` and
//! others give a message with its fields:
//! <https://systemd.io/JOURNAL_NATIVE_PROTOCOL/>.

use super::format::le64;

/// A message has no more fields than this.
const MOST: usize = 1024;

/// Programs name their fields with capital letters, digits and `_`. Names that start
/// with `_` are those that we know to be true, so nobody else gives them.
fn is_name(name: &[u8]) -> bool {
    let good = |byte: &u8| byte.is_ascii_uppercase() || byte.is_ascii_digit() || *byte == b'_';
    (1..=64).contains(&name.len())
        && name.iter().all(good)
        && name.first().is_some_and(u8::is_ascii_uppercase)
}

/// The messages of a datagram, each as its fields `NAME=value`. What is damaged ends
/// the message that it is in.
pub fn parse(mut rest: &[u8]) -> Vec<Vec<Vec<u8>>> {
    let mut messages = Vec::new();
    let mut fields: Vec<Vec<u8>> = Vec::new();
    while !rest.is_empty() {
        let end = rest.iter().position(|byte| *byte == b'\n');
        let line = rest.get(..end.unwrap_or(rest.len())).unwrap_or_default();
        let after = end.and_then(|end| rest.get(end + 1..)).unwrap_or_default();
        rest = after;
        if line.is_empty() {
            messages.push(std::mem::take(&mut fields));
            continue;
        }
        let found = match line.iter().position(|byte| *byte == b'=') {
            Some(equals) => {
                let name = line.get(..equals).unwrap_or_default();
                is_name(name).then(|| line.to_vec())
            }
            // A name alone: the size of the value, the value, and the end of the line.
            None => {
                let Some(value) = after.get(8..).filter(|_| end.is_some()) else {
                    break;
                };
                let size = usize::try_from(le64(after, 0)).unwrap_or(usize::MAX);
                let Some((value, more)) = value.split_at_checked(size) else {
                    break;
                };
                let Some(more) = more.strip_prefix(b"\n") else {
                    break;
                };
                rest = more;
                is_name(line).then(|| [line, b"=", value].concat())
            }
        };
        fields.extend(found.filter(|_| fields.len() < MOST));
    }
    messages.push(fields);
    messages.retain(|fields| !fields.is_empty());
    messages
}

/// The value of a field of a message.
pub fn value<'a>(fields: &'a [Vec<u8>], name: &str) -> Option<&'a [u8]> {
    fields.iter().find_map(|field| {
        field
            .strip_prefix(name.as_bytes())
            .and_then(|rest| rest.strip_prefix(b"="))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(datagram: &[u8]) -> Vec<Vec<String>> {
        parse(datagram)
            .into_iter()
            .map(|fields| {
                fields
                    .iter()
                    .map(|field| String::from_utf8_lossy(field).into_owned())
                    .collect()
            })
            .collect()
    }

    #[test]
    fn both_forms_of_a_field() {
        let mut datagram = b"MESSAGE_ID=01\nMESSAGE\n".to_vec();
        datagram.extend(7u64.to_le_bytes());
        datagram.extend(b"one\ntwo\nPRIORITY=4\nA=x=y\n");
        assert_eq!(
            texts(&datagram),
            [["MESSAGE_ID=01", "MESSAGE=one\ntwo", "PRIORITY=4", "A=x=y"]]
        );
        assert_eq!(texts(b"A=1\n\nB=2\nC="), [vec!["A=1"], vec!["B=2", "C="]]);
        let fields = parse(b"AB=1\nA=2\n").remove(0);
        assert_eq!(value(&fields, "A"), Some(&b"2"[..]));
        assert_eq!(value(&fields, "B"), None);
    }

    #[test]
    fn what_nobody_may_say() {
        let text = b"_PID=1\n1A=x\na=x\n=x\n.CONTROL=1\n#x=1\nA B=1\nGOOD=1\n";
        assert_eq!(texts(text), [["GOOD=1"]]);
        for bad in [
            &b"A=1\nMESSAGE"[..],
            b"A=1\nMESSAGE\n",
            b"A=1\nMESSAGE\n\xff\xff\xff\xff\xff\xff\xff\xffabc\n",
        ] {
            assert_eq!(texts(bad), [["A=1"]]);
        }
        assert!(parse(b"").is_empty());
        assert!(parse(b"\n\n\n").is_empty());
        assert_eq!(parse("A=1\n".repeat(5000).as_bytes())[0].len(), MOST);
    }
}
