//! Turns source text into tokens.

use crate::diagnostics::{Diagnostic, Span};

#[derive(Clone, Debug, PartialEq)]
pub enum Token {
    Int(i64),
    /// 9223372036854775808, which only fits in an int with a minus before it.
    SmallestInt,
    Float(f64),
    /// A string literal, split around its `{...}` interpolations.
    Str(Vec<StringPart>),
    Ident(String),
    Keyword(Keyword),
    Symbol(&'static str),
    /// Only produced when the lexer is asked to keep comments.
    Comment,
    Eof,
}

#[derive(Clone, Debug, PartialEq)]
pub enum StringPart {
    Text(String),
    /// The source range of an interpolated expression.
    Code { start: u32, end: u32 },
}

macro_rules! keywords {
    ($($name:ident => $text:literal),* $(,)?) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum Keyword { $($name),* }

        impl Keyword {
            pub fn from_text(text: &str) -> Option<Keyword> {
                match text {
                    $($text => Some(Keyword::$name),)*
                    _ => None,
                }
            }

            pub fn text(self) -> &'static str {
                match self {
                    $(Keyword::$name => $text),*
                }
            }
        }
    };
}

keywords! {
    Fn => "fn",
    Struct => "struct",
    Enum => "enum",
    Import => "import",
    As => "as",
    Let => "let",
    Const => "const",
    If => "if",
    Else => "else",
    While => "while",
    For => "for",
    In => "in",
    Match => "match",
    Return => "return",
    Break => "break",
    Continue => "continue",
    True => "true",
    False => "false",
    None => "none",
    Try => "try",
    Spawn => "spawn",
    Extern => "extern",
}

#[derive(Clone, Debug)]
pub struct SpannedToken {
    pub token: Token,
    pub span: Span,
    /// True when this is the first token on its line.
    pub starts_line: bool,
}

/// Longer symbols come first so that `=>` is not read as `=` then `>`.
const SYMBOLS: &[&str] = &[
    "..=", "->", "=>", "==", "!=", "<=", ">=", "&&", "||", "??", "+=", "-=", "*=", "/=", "%=",
    "..", "<<", "+", "-", "*", "/", "%", "=", "<", ">", "!", "?", "&", "|", "^", "~", ".", ",",
    ":", ";", "(", ")", "[", "]", "{", "}",
];

pub fn lex(text: &str, file: u32) -> Result<Vec<SpannedToken>, Diagnostic> {
    Lexer::new(text, file, 0, text.len(), false).run()
}

/// Lexes part of a file. Used for the code inside string interpolations.
pub fn lex_range(
    text: &str,
    file: u32,
    start: usize,
    end: usize,
) -> Result<Vec<SpannedToken>, Diagnostic> {
    Lexer::new(text, file, start, end, false).run()
}

/// Lexes a file and keeps comment tokens. Used by the formatter.
pub fn lex_with_comments(text: &str, file: u32) -> Result<Vec<SpannedToken>, Diagnostic> {
    Lexer::new(text, file, 0, text.len(), true).run()
}

struct Lexer<'a> {
    text: &'a str,
    bytes: &'a [u8],
    file: u32,
    position: usize,
    end: usize,
    keep_comments: bool,
}

impl<'a> Lexer<'a> {
    fn new(text: &'a str, file: u32, start: usize, end: usize, keep_comments: bool) -> Lexer<'a> {
        Lexer {
            text,
            bytes: text.as_bytes(),
            file,
            position: start,
            end,
            keep_comments,
        }
    }

    fn peek(&self, ahead: usize) -> u8 {
        let index = self.position + ahead;
        if index < self.end {
            self.bytes[index]
        } else {
            0
        }
    }

    fn span_from(&self, start: usize) -> Span {
        Span {
            file: self.file,
            start: start as u32,
            end: self.position as u32,
        }
    }

    fn run(mut self) -> Result<Vec<SpannedToken>, Diagnostic> {
        let mut tokens = Vec::new();
        let mut starts_line = true;

        loop {
            // Skip whitespace, remembering line breaks.
            while self.position < self.end && self.peek(0).is_ascii_whitespace() {
                if self.peek(0) == b'\n' {
                    starts_line = true;
                }
                self.position += 1;
            }

            let start = self.position;
            if self.position >= self.end {
                tokens.push(SpannedToken {
                    token: Token::Eof,
                    span: self.span_from(start),
                    starts_line: true,
                });
                return Ok(tokens);
            }

            if self.peek(0) == b'/' && self.peek(1) == b'/' {
                while self.position < self.end && self.peek(0) != b'\n' {
                    self.position += 1;
                }
                if self.keep_comments {
                    tokens.push(SpannedToken {
                        token: Token::Comment,
                        span: self.span_from(start),
                        starts_line,
                    });
                    starts_line = false;
                }
                continue;
            }

            let token = self.next_token()?;
            tokens.push(SpannedToken {
                token,
                span: self.span_from(start),
                starts_line,
            });
            starts_line = false;
        }
    }

    fn next_token(&mut self) -> Result<Token, Diagnostic> {
        let start = self.position;
        let first = self.peek(0);

        if first.is_ascii_digit() {
            return self.number();
        }
        if first == b'"' {
            return self.string();
        }
        if first.is_ascii_alphabetic() || first == b'_' {
            while self.peek(0).is_ascii_alphanumeric() || self.peek(0) == b'_' {
                self.position += 1;
            }
            let word = &self.text[start..self.position];
            return Ok(match Keyword::from_text(word) {
                Some(keyword) => Token::Keyword(keyword),
                None => Token::Ident(word.to_string()),
            });
        }

        let rest = &self.bytes[start..self.end];
        for symbol in SYMBOLS {
            if rest.starts_with(symbol.as_bytes()) {
                self.position += symbol.len();
                return Ok(Token::Symbol(symbol));
            }
        }

        let character = self.text[start..].chars().next().unwrap();
        self.position += character.len_utf8();
        let mut diagnostic = Diagnostic::new(
            self.span_from(start),
            format!("unexpected character `{character}`"),
        );
        if character == '\'' || character == '`' {
            diagnostic = diagnostic.help("strings use double quotes, like \"hello\"");
        }
        Err(diagnostic)
    }

    fn number(&mut self) -> Result<Token, Diagnostic> {
        let start = self.position;

        for (prefix, radix) in [("0x", 16), ("0b", 2)] {
            if self.text[start..].starts_with(prefix) {
                self.position += 2;
                while self.peek(0).is_ascii_alphanumeric() || self.peek(0) == b'_' {
                    self.position += 1;
                }
                let digits = self.text[start + 2..self.position].replace('_', "");
                return u64::from_str_radix(&digits, radix)
                    .map(|value| Token::Int(value as i64))
                    .map_err(|_| Diagnostic::new(self.span_from(start), "invalid number"));
            }
        }

        let mut is_float = false;
        self.digits();
        if self.peek(0) == b'.' && self.peek(1).is_ascii_digit() {
            is_float = true;
            self.position += 1;
            self.digits();
        }
        if matches!(self.peek(0), b'e' | b'E') {
            let sign = usize::from(matches!(self.peek(1), b'+' | b'-'));
            if self.peek(1 + sign).is_ascii_digit() {
                is_float = true;
                self.position += 1 + sign;
                self.digits();
            }
        }

        let digits = self.text[start..self.position].replace('_', "");
        if is_float {
            return Ok(Token::Float(digits.parse().unwrap()));
        }
        match digits.parse::<i64>() {
            Ok(value) => Ok(Token::Int(value)),
            Err(_) if digits == "9223372036854775808" => Ok(Token::SmallestInt),
            Err(_) => Err(number_too_big(self.span_from(start))),
        }
    }

    fn digits(&mut self) {
        while self.peek(0).is_ascii_digit() || self.peek(0) == b'_' {
            self.position += 1;
        }
    }

    fn string(&mut self) -> Result<Token, Diagnostic> {
        let start = self.position;
        self.position += 1;
        let mut parts = Vec::new();
        let mut text: Vec<u8> = Vec::new();

        loop {
            if self.position >= self.end {
                self.position = start + 1;
                return Err(Diagnostic::new(
                    self.span_from(start),
                    "this string is never closed",
                )
                .help("add a closing `\"`"));
            }
            let byte = self.peek(0);
            match byte {
                b'"' => {
                    self.position += 1;
                    break;
                }
                b'\\' => self.escape(&mut text)?,
                b'{' => {
                    if !text.is_empty() {
                        parts.push(StringPart::Text(take_utf8(&mut text)));
                    }
                    let open = self.position;
                    self.position += 1;
                    let code_start = self.position;
                    self.skip_interpolation(open)?;
                    let code_end = self.position - 1;
                    if self.text[code_start..code_end].trim().is_empty() {
                        return Err(Diagnostic::new(
                            self.span_from(open),
                            "there is nothing inside these braces",
                        )
                        .help("to print a literal brace, write `\\{`"));
                    }
                    parts.push(StringPart::Code {
                        start: code_start as u32,
                        end: code_end as u32,
                    });
                }
                _ => {
                    text.push(byte);
                    self.position += 1;
                }
            }
        }

        if !text.is_empty() || parts.is_empty() {
            parts.push(StringPart::Text(take_utf8(&mut text)));
        }
        Ok(Token::Str(parts))
    }

    fn escape(&mut self, text: &mut Vec<u8>) -> Result<(), Diagnostic> {
        let start = self.position;
        let code = self.peek(1);
        self.position += 2;
        let byte = match code {
            b'n' => b'\n',
            b't' => b'\t',
            b'r' => b'\r',
            b'0' => 0,
            b'e' => 0x1b,
            b'"' | b'\\' | b'{' | b'}' => code,
            b'u' => {
                // \u{1F600}
                let rest = &self.text[self.position.min(self.end)..self.end];
                let parsed = rest
                    .strip_prefix('{')
                    .and_then(|rest| rest.split_once('}'))
                    .and_then(|(digits, _)| {
                        let value = u32::from_str_radix(digits, 16).ok()?;
                        Some((digits.len(), char::from_u32(value)?))
                    });
                let Some((length, character)) = parsed else {
                    return Err(Diagnostic::new(
                        self.span_from(start),
                        "invalid unicode escape",
                    )
                    .help("write it like `\\u{1F600}`"));
                };
                self.position += length + 2;
                let mut buffer = [0; 4];
                text.extend_from_slice(character.encode_utf8(&mut buffer).as_bytes());
                return Ok(());
            }
            _ => {
                self.position = (start + 1).min(self.end);
                return Err(
                    Diagnostic::new(self.span_from(start), "unknown escape sequence")
                        .help("valid escapes are \\n \\t \\r \\0 \\e \\\" \\\\ \\{ \\} and \\u{...}"),
                );
            }
        };
        text.push(byte);
        Ok(())
    }

    /// Moves past the `}` that closes an interpolation, allowing for nested
    /// braces and nested strings.
    fn skip_interpolation(&mut self, open: usize) -> Result<(), Diagnostic> {
        let mut depth = 1;
        while self.position < self.end {
            match self.peek(0) {
                b'"' => {
                    self.string()?;
                    continue;
                }
                b'{' => depth += 1,
                b'}' => depth -= 1,
                _ => {}
            }
            self.position += 1;
            if depth == 0 {
                return Ok(());
            }
        }
        self.position = open + 1;
        Err(
            Diagnostic::new(self.span_from(open), "this `{` is never closed")
                .help("to print a literal brace, write `\\{`"),
        )
    }
}

fn take_utf8(bytes: &mut Vec<u8>) -> String {
    String::from_utf8(std::mem::take(bytes)).expect("source text is valid UTF-8")
}

pub fn number_too_big(span: Span) -> Diagnostic {
    Diagnostic::new(span, "this number is too big for an int")
        .help("the largest int is 9223372036854775807; add `.0` to make it a float")
}
