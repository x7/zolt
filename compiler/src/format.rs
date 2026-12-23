//! `zolt fmt`: tidies spacing and indentation.
//!
//! Works on tokens rather than the syntax tree, so comments and line breaks
//! stay where the author put them.

use crate::diagnostics::Diagnostic;
use crate::lexer::{lex_with_comments, Keyword, SpannedToken, Token};

const INDENT: &str = "    ";

pub fn format(text: &str) -> Result<String, Diagnostic> {
    if text.contains("\r\n") {
        // Files keep the kind of line endings they have.
        let formatted = format(&crate::files::clean_source(text))?;
        return Ok(formatted.replace('\n', "\r\n"));
    }
    // Anything that doesn't parse is left alone.
    crate::parser::parse_module(text, 0)?;
    let tokens = lex_with_comments(text, 0)?;
    let output = Formatter { text, tokens }.run();
    debug_assert!(crate::parser::parse_module(&output, 0).is_ok());
    Ok(output)
}

struct Formatter<'a> {
    text: &'a str,
    tokens: Vec<SpannedToken>,
}

impl Formatter<'_> {
    fn source(&self, index: usize) -> &str {
        let span = self.tokens[index].span;
        &self.text[span.start as usize..span.end as usize]
    }

    fn symbol(&self, index: usize) -> &str {
        match self.tokens[index].token {
            Token::Symbol(symbol) => symbol,
            _ => "",
        }
    }

    fn run(&self) -> String {
        let mut output = String::new();
        // For every open bracket: the indentation of the lines inside it.
        let mut open: Vec<usize> = Vec::new();
        let mut line_indent = 0;
        let count = self.tokens.len() - 1;

        for index in 0..count {
            let token = &self.tokens[index];
            let starts_line = token.starts_line || index == 0;
            if starts_line {
                if index > 0 {
                    output.push('\n');
                    if self.blank_line_before(index) {
                        output.push('\n');
                    }
                }
                line_indent = self.indent_for_line(index, &open);
                output.push_str(&INDENT.repeat(line_indent));
            } else if self.space_between(index - 1, index) {
                output.push(' ');
            }

            output.push_str(self.source(index).trim_end());
            match self.symbol(index) {
                "(" | "[" | "{" => open.push(line_indent + 1),
                ")" | "]" | "}" => {
                    open.pop();
                }
                _ => {}
            }
        }
        if !output.is_empty() {
            output.push('\n');
        }
        output
    }

    /// Keeps single blank lines, but not at the edges of a block.
    fn blank_line_before(&self, index: usize) -> bool {
        let previous = self.tokens[index - 1].span.end as usize;
        let start = self.tokens[index].span.start as usize;
        let gap = self.text[previous..start].matches('\n').count();
        let after_open = matches!(self.symbol(index - 1), "(" | "[" | "{");
        let before_close = matches!(self.symbol(index), ")" | "]" | "}");
        gap > 1 && !after_open && !before_close
    }

    fn indent_for_line(&self, index: usize, open: &[usize]) -> usize {
        let inside = open.last().copied().unwrap_or(0);
        match self.symbol(index) {
            ")" | "]" | "}" => inside.saturating_sub(1),
            // Lines that carry on the previous one are indented further.
            "." | "+" | "*" | "/" | "%" | "&&" | "||" | "??" | "==" | "!=" | "<=" | ">=" => {
                inside + 1
            }
            _ => inside,
        }
    }

    /// Whether a `-`, `!` or similar stands in front of a value instead of
    /// between two.
    fn is_prefix(&self, index: usize) -> bool {
        // A `-` at the start of a line never continues the line before.
        if index == 0 || self.tokens[index].starts_line {
            return true;
        }
        match &self.tokens[index - 1].token {
            Token::Symbol(symbol) => !matches!(*symbol, ")" | "]" | "}" | "?" | "!"),
            Token::Keyword(keyword) => {
                !matches!(keyword, Keyword::True | Keyword::False | Keyword::None)
            }
            Token::Comment => true,
            _ => false,
        }
    }

    /// Whether a `<` or `>` belongs to type arguments. Those are written
    /// without spaces, while comparisons usually aren't; when neither side
    /// has a space, look for the matching bracket.
    fn is_type_bracket(&self, index: usize) -> bool {
        let is_open = self.symbol(index) == "<";
        let mut depth = 0;
        let mut position = index;
        loop {
            match self.symbol(position) {
                "<" => depth += 1,
                ">" => depth -= 1,
                "," | "[" | "]" | "{" | "}" | ":" | "?" | "!" | "." | "(" | ")" | "->" => {}
                "" => match &self.tokens[position].token {
                    Token::Ident(_) | Token::Keyword(Keyword::Fn) => {}
                    _ => return false,
                },
                _ => return false,
            }
            if depth == 0 {
                break;
            }
            if is_open {
                position += 1;
                if position >= self.tokens.len() || self.tokens[position].token == Token::Eof {
                    return false;
                }
            } else {
                if position == 0 {
                    return false;
                }
                position -= 1;
            }
        }
        let open = if is_open { index } else { position };
        // Type arguments follow a name directly.
        open > 0
            && matches!(self.tokens[open - 1].token, Token::Ident(_))
            && self.tokens[open - 1].span.end == self.tokens[open].span.start
    }

    fn space_between(&self, left: usize, right: usize) -> bool {
        let (left_symbol, right_symbol) = (self.symbol(left), self.symbol(right));
        if self.tokens[right].token == Token::Comment {
            return true;
        }
        if matches!(self.tokens[left].token, Token::Keyword(_)) {
            // `fn(int)` is a type; `if (x)` and `return [1]` need a space.
            let is_value = matches!(
                self.tokens[left].token,
                Token::Keyword(Keyword::None | Keyword::True | Keyword::False)
            );
            if self.tokens[left].token == Token::Keyword(Keyword::Fn) {
                return right_symbol != "(";
            }
            if !is_value {
                return !matches!(right_symbol, "," | ")" | "]" | ";");
            }
        }

        match right_symbol {
            "," | ";" | ")" | "]" | ":" | "." | ".." | "..=" => return false,
            "(" | "[" => {
                let after_value = match &self.tokens[left].token {
                    Token::Ident(_) | Token::Str(_) => true,
                    Token::Symbol(symbol) => matches!(*symbol, ")" | "]"),
                    _ => false,
                };
                if after_value || (left_symbol == ">" && self.is_type_bracket(left)) {
                    return false;
                }
            }
            "?" => return false,
            "!" if !self.is_prefix(right) || left_symbol == "?" => return false,
            "<" | ">" if self.is_type_bracket(right) => return false,
            _ => {}
        }
        match left_symbol {
            "(" | "[" | "." | ".." | "..=" | "~" => return false,
            "-" | "!" if self.is_prefix(left) => return false,
            "<" if self.is_type_bracket(left) => return false,
            // `>>` is two tokens, which have to stay together.
            ">" if right_symbol == ">" => {
                return self.tokens[left].span.end != self.tokens[right].span.start;
            }
            "{" => return right_symbol != "}" && !self.is_tight_brace(left),
            _ => {}
        }
        if right_symbol == "}" {
            return !self.is_tight_brace(self.matching_open(right));
        }
        true
    }

    fn matching_open(&self, close: usize) -> usize {
        let mut depth = 0;
        for index in (0..=close).rev() {
            match self.symbol(index) {
                "}" => depth += 1,
                "{" => {
                    depth -= 1;
                    if depth == 0 {
                        return index;
                    }
                }
                _ => {}
            }
        }
        0
    }

    /// Maps and map types are written `{"a": 1}`, while blocks and struct
    /// literals get spaces inside the braces.
    fn is_tight_brace(&self, open: usize) -> bool {
        if open == 0 {
            return false;
        }
        match &self.tokens[open - 1].token {
            Token::Symbol(symbol) => matches!(
                *symbol,
                "(" | "," | "=" | ":" | "[" | "{" | "->" | "??" | "==" | "!=" | "<"
            ),
            Token::Keyword(keyword) => matches!(keyword, Keyword::Return | Keyword::In),
            _ => false,
        }
    }
}
