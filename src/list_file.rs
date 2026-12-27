//! What CMake itself accepts as a file.
//!
//! The grammar takes more than CMake does (`message\n("a")`, `[[a]]b`), and recovers silently
//! from some errors. These are the rules of CMake's own reader, `cmListFileLexer` and
//! `cmListFileParser`: they decide whether a file is valid, not what is in it.

/// Why CMake stops, and the byte range it stops at.
pub type FileError = (&'static str, usize, usize);

#[derive(Clone, Copy, PartialEq)]
enum Token {
    Newline,
    Space,
    Identifier,
    Open,
    Close,
    /// An unquoted or quoted argument.
    Argument,
    BracketArgument,
    BracketComment,
    LineComment,
    Bad(&'static str),
}

/// Whether an argument can follow without a space. After most tokens CMake only warns.
#[derive(Clone, Copy, PartialEq)]
enum Separation {
    Okay,
    Warning,
    Error,
}

pub fn first_error(source: &str) -> Option<FileError> {
    let bytes = source.as_bytes();
    let mut at = if source.starts_with('\u{feff}') { 3 } else { 0 };
    // A command starts on a line of its own.
    let mut on_new_line = true;
    // Inside a command, the number of open parentheses.
    let mut depth = 0usize;
    let mut separation = Separation::Okay;
    while at < bytes.len() {
        let (token, end) = next_token(bytes, at);
        let error = |why| Some((why, at, end));
        if let Token::Bad(why) = token {
            return error(why);
        }
        if depth == 0 {
            match token {
                Token::Newline => on_new_line = true,
                Token::BracketComment => on_new_line = false,
                Token::Space | Token::LineComment => {}
                Token::Identifier if on_new_line => {
                    let open = end + spaces(&bytes[end..]);
                    if bytes.get(open) != Some(&b'(') {
                        return Some(("expected ( after the command name", at, end));
                    }
                    on_new_line = false;
                    depth = 1;
                    separation = Separation::Okay;
                    at = open + 1;
                    continue;
                }
                Token::Identifier => return error("expected a new line"),
                _ => return error("expected a command name"),
            }
        } else {
            let is_argument = matches!(
                token,
                Token::Identifier | Token::Argument | Token::BracketArgument
            );
            if is_argument
                && (separation == Separation::Error
                    || (separation == Separation::Warning && token == Token::BracketArgument))
            {
                return error("expected a space before the argument");
            }
            separation = match token {
                Token::Open => {
                    depth += 1;
                    Separation::Okay
                }
                Token::Close => {
                    depth -= 1;
                    Separation::Warning
                }
                Token::BracketArgument | Token::BracketComment => Separation::Error,
                Token::Identifier | Token::Argument => Separation::Warning,
                _ => Separation::Okay,
            };
        }
        at = end;
    }
    (depth > 0).then_some(("missing )", bytes.len(), bytes.len()))
}

fn spaces(rest: &[u8]) -> usize {
    rest.iter()
        .take_while(|b| matches!(b, b' ' | b'\t' | b'\r'))
        .count()
}

/// The token at `at` and where it ends.
fn next_token(bytes: &[u8], at: usize) -> (Token, usize) {
    let rest = &bytes[at..];
    let comment = rest[0] == b'#';
    if let Some(open) = bracket_open(&rest[usize::from(comment)..]) {
        let from = at + usize::from(comment) + open;
        // `[=[` closes with `]=]`: as many `=` as it opened with.
        let mut close = vec![b'='; open - 2];
        close.insert(0, b']');
        close.push(b']');
        return match bytes[from..].windows(open).position(|w| w == close) {
            Some(n) if comment => (Token::BracketComment, from + n + open),
            Some(n) => (Token::BracketArgument, from + n + open),
            None => (Token::Bad("unterminated bracket"), from),
        };
    }
    match rest[0] {
        b'\n' => (Token::Newline, at + 1),
        b' ' | b'\t' | b'\r' => (Token::Space, at + spaces(rest)),
        b'#' => {
            let len = rest.iter().take_while(|b| **b != b'\n').count();
            (Token::LineComment, at + len)
        }
        b'(' => (Token::Open, at + 1),
        b')' => (Token::Close, at + 1),
        b'"' => match quoted(rest) {
            Some(len) => (Token::Argument, at + len),
            None => (Token::Bad("unterminated string"), at + 1),
        },
        _ => {
            let name = rest
                .iter()
                .take_while(|b| b.is_ascii_alphanumeric() || **b == b'_')
                .count();
            let name = if rest[0].is_ascii_digit() { 0 } else { name };
            match unquoted(rest) {
                len if len > name => (Token::Argument, at + len),
                _ if name > 0 => (Token::Identifier, at + name),
                _ => (Token::Bad("unexpected character"), at + 1),
            }
        }
    }
}

/// The length of `[[`, `[=[`, `[==[`, ...
fn bracket_open(rest: &[u8]) -> Option<usize> {
    let equals = rest
        .strip_prefix(b"[")?
        .iter()
        .take_while(|b| **b == b'=')
        .count();
    (rest.get(equals + 1) == Some(&b'[')).then_some(equals + 2)
}

/// The length of a string that starts with `"`, which can span lines.
fn quoted(rest: &[u8]) -> Option<usize> {
    let mut i = 1;
    loop {
        match rest.get(i)? {
            b'"' => return Some(i + 1),
            b'\\' if rest.get(i + 1).is_some_and(|b| *b != 0) => i += 2,
            _ => i += 1,
        }
    }
}

/// The length of an unquoted argument, `-Da="b c"$(D)` included.
fn unquoted(rest: &[u8]) -> usize {
    let mut len = 0;
    while let Some(n) = unquoted_piece(&rest[len..], len > 0) {
        len += n;
    }
    len
}

/// One character, or one `$(NAME)` or `"..."` as old files have them, of an unquoted argument.
/// It cannot start with a string.
fn unquoted_piece(rest: &[u8], inside: bool) -> Option<usize> {
    match rest.first()? {
        b'$' => Some(make_variable(rest).unwrap_or(1)),
        b'\\' => rest
            .get(1)
            .is_some_and(|b| !matches!(b, 0 | b'\n'))
            .then_some(2),
        b'"' if inside => {
            let mut i = 1;
            while rest.get(i)? != &b'"' {
                i += match rest[i] {
                    b' ' | b'\t' => 1,
                    _ => unquoted_piece(&rest[i..], false)?,
                };
            }
            Some(i + 1)
        }
        0 | b' ' | b'\t' | b'\r' | b'\n' | b'(' | b')' | b'#' | b'"' => None,
        _ => Some(1),
    }
}

/// The length of `$(NAME)`.
fn make_variable(rest: &[u8]) -> Option<usize> {
    let name = rest
        .strip_prefix(b"$(")?
        .iter()
        .take_while(|b| b.is_ascii_alphanumeric() || **b == b'_')
        .count();
    (rest.get(name + 2) == Some(&b')')).then_some(name + 3)
}

#[cfg(test)]
mod tests {
    use super::first_error;

    #[test]
    fn valid_files_are_accepted() {
        for source in [
            "",
            "\u{feff}message(a)\r\n",
            "message (\n  a\n  (b)c \"d\"e\n)  # end\n",
            "message(STATUS \"a\0b\") # \0\n",
            "#[[ a\n]] #[=[ ]] ]=] # b\nset(a [[]] [=[ ]] ]=])\n",
            "#[=[\n#]]\nmessage(a)\n#]==]=]\nmessage(b)\n",
            "#[a] b\n#[== c\nmessage(a)\n",
            "set(A -Da=\"b c\"$(D) $ENV{e(x)} [ [= a[1] \\; \\( \"\\\"\n\")\n",
            "message(\"${var with space}\")\n",
            "function(f)\na()\nendif()\n",
        ] {
            assert_eq!(first_error(source), None, "{source:?}");
        }
    }

    #[test]
    fn an_error_is_reported_where_cmake_stops() {
        for (source, at) in [
            ("message\n  (\"a\")\n", 0),
            ("message", 0),
            ("a(b) c(d)\n", 5),
            ("a(b) [[c]]\n", 5),
            ("#[[a\n]] b(c)\n", 8),
            ("a(\nb(c)\n", 8),
            ("a(b))\n", 4),
            ("a(b [[c]]d)\n", 9),
            ("a(\"b\"[[c]])\n", 5),
            ("a(\"b\" #[[c]]\"d\")\n", 12),
            ("a(b \")\n", 4),
            ("a(b [=[c]])\n", 4),
            ("#[=[\n#]]\n", 0),
            ("a(b\0c)\n", 3),
            ("a-b(c)\n", 0),
        ] {
            assert_eq!(first_error(source).map(|e| e.1), Some(at), "{source:?}");
        }
    }
}
