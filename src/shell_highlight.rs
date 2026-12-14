// Display-only shell highlighting. Every span is a slice of the original command.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ShellColor {
    Command,
    Flag,
    Quoted,
    Variable,
    Operator,
    Comment,
}

pub(crate) fn highlight<'a>(source: &'a str, mut emit: impl FnMut(&'a str, Option<ShellColor>)) {
    use ShellColor::*;

    let mut rest = source;
    let mut quote = None;
    let mut expect_command = true;
    let mut redirect = false;
    let mut word = None;
    while let Some(ch) = rest.chars().next() {
        let mut bytes = ch.len_utf8();
        let color = match (quote, ch) {
            (Some('\''), '\'') | (Some('"'), '"') => {
                quote = None;
                Some(Quoted)
            }
            (Some('\''), _) => Some(Quoted),
            (_, '\\') => {
                bytes += rest[bytes..].chars().next().map_or(0, char::len_utf8);
                if quote.is_some() {
                    Some(Quoted)
                } else {
                    let color = word.unwrap_or_else(|| {
                        let color = (expect_command && !redirect).then_some(Command);
                        if color.is_some() {
                            expect_command = false;
                        }
                        color
                    });
                    word = Some(color);
                    color
                }
            }
            (_, '$') if variable_len(rest) > 1 => {
                bytes = variable_len(rest);
                if word.is_none() && expect_command && !redirect {
                    expect_command = false;
                }
                word.get_or_insert(None);
                Some(Variable)
            }
            (Some('"'), _) => Some(Quoted),
            (None, '\'' | '"') => {
                if !redirect {
                    expect_command = false;
                }
                quote = Some(ch);
                word.get_or_insert(None);
                Some(Quoted)
            }
            (None, '#') if word.is_none() => {
                bytes = rest.find('\n').unwrap_or(rest.len());
                Some(Comment)
            }
            (None, '|' | '&' | ';' | '(' | ')' | '<' | '>') => {
                let operator = [
                    "<<<", "<<-", ">>", "<<", ">&", "<&", "<>", ">|", "||", "|&", "&&", ";;",
                ]
                .into_iter()
                .find(|operator| rest.starts_with(operator));
                bytes = operator.map_or(bytes, str::len);
                redirect = matches!(ch, '<' | '>');
                if !redirect {
                    expect_command = true;
                }
                word = None;
                Some(Operator)
            }
            (None, ch) if ch.is_whitespace() => {
                if word.is_some() {
                    redirect = false;
                }
                if ch == '\n' {
                    expect_command = true;
                    redirect = false;
                }
                word = None;
                None
            }
            (None, _) => {
                // Scan the ordinary part of a word together, leaving quotes
                // and expansions to the branches above.
                bytes = rest
                    .char_indices()
                    .skip(1)
                    .find(|(_, c)| c.is_whitespace() || "'\"\\$|&;()<>".contains(*c))
                    .map_or(rest.len(), |(index, _)| index);
                if word.is_none() {
                    let color = if !redirect && expect_command {
                        expect_command = false;
                        Command
                    } else if !redirect && ch == '-' {
                        Flag
                    } else {
                        word = Some(None);
                        emit(&rest[..bytes], None);
                        rest = &rest[bytes..];
                        continue;
                    };
                    word = Some(Some(color));
                }
                word.flatten()
            }
            _ => unreachable!("only single and double quotes are tracked"),
        };
        emit(&rest[..bytes], color);
        rest = &rest[bytes..];
    }
}

fn variable_len(source: &str) -> usize {
    let name = &source[1..];
    if name.starts_with('{') {
        return name.find('}').map_or(1, |end| end + 2);
    }
    if name.starts_with(|ch: char| "?@*#$!-".contains(ch) || ch.is_ascii_digit()) {
        return 2;
    }
    1 + name
        .bytes()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == b'_')
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_command_and_distinguishes_shell_syntax() {
        use ShellColor::*;

        let command =
            "printf --format=\"🦀 $NAME\" '$LITERAL' | sed -n ${LINE} >> file\ncat < file";
        let mut tokens = Vec::new();
        highlight(command, |text, color| tokens.push((text, color)));
        assert_eq!(
            tokens.iter().map(|(text, _)| *text).collect::<String>(),
            command
        );
        for token in [
            ("printf", Some(Command)),
            ("--format=", Some(Flag)),
            ("$NAME", Some(Variable)),
            ("|", Some(Operator)),
            ("sed", Some(Command)),
            ("-n", Some(Flag)),
            ("${LINE}", Some(Variable)),
            (">>", Some(Operator)),
            ("cat", Some(Command)),
            ("<", Some(Operator)),
        ] {
            assert!(tokens.contains(&token), "{token:?}: {tokens:?}");
        }
        assert!(
            !tokens
                .iter()
                .any(|(text, color)| text.contains("LITERAL") && *color == Some(Variable))
        );
    }
}
