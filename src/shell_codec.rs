const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn encode(input: &[u8]) -> String {
    let mut output = String::with_capacity(input.len().div_ceil(3) * 4);
    for group in input.chunks(3) {
        let a = group[0];
        let b = *group.get(1).unwrap_or(&0);
        let c = *group.get(2).unwrap_or(&0);
        output.push(ALPHABET[usize::from(a >> 2)] as char);
        output.push(ALPHABET[usize::from((a & 3) << 4 | b >> 4)] as char);
        output.push(if group.len() > 1 {
            ALPHABET[usize::from((b & 15) << 2 | c >> 6)] as char
        } else {
            '='
        });
        output.push(if group.len() > 2 {
            ALPHABET[usize::from(c & 63)] as char
        } else {
            '='
        });
    }
    output
}

pub fn decode(input: &str) -> Option<Vec<u8>> {
    if !input.len().is_multiple_of(4) || input.len() > 128 * 1024 {
        return None;
    }
    let mut output = Vec::with_capacity(input.len() / 4 * 3);
    let count = input.len() / 4;
    for (index, group) in input.as_bytes().chunks_exact(4).enumerate() {
        let a = index_of(group[0])?;
        let b = index_of(group[1])?;
        output.push(a << 2 | b >> 4);
        if group[2] == b'=' && group[3] == b'=' && index + 1 == count {
            continue;
        }
        let c = index_of(group[2])?;
        output.push(b << 4 | c >> 2);
        if group[3] == b'=' && index + 1 == count {
            continue;
        }
        output.push(c << 6 | index_of(group[3])?);
    }
    Some(output)
}

fn index_of(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

pub(crate) fn strip_ansi(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\x1b' {
            output.push(ch);
            continue;
        }
        match chars.next() {
            Some('[') => {
                for next in chars.by_ref() {
                    if next.is_ascii_alphabetic() || next == '~' {
                        break;
                    }
                }
            }
            Some(']') => {
                while let Some(next) = chars.next() {
                    if next == '\x07' || (next == '\x1b' && chars.next_if_eq(&'\\').is_some()) {
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn roundtrips_shell_input_and_rejects_unexpected_wire_data() {
        for value in ["", "a", "ab", "abc", "pwd\n", "雪"] {
            assert_eq!(decode(&encode(value.as_bytes())).unwrap(), value.as_bytes());
        }
        assert_eq!(encode(b"pwd\n"), "cHdkCg==");
        assert!(decode("YQ=*").is_none());
        assert!(decode("YQ==YQ==").is_none());
    }
}
