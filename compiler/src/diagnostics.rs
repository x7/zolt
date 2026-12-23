//! Source locations and error reporting.

use std::fmt::Write;

/// A range of bytes inside one source file.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Span {
    pub file: u32,
    pub start: u32,
    pub end: u32,
}

impl Span {
    pub fn to(self, other: Span) -> Span {
        Span {
            file: self.file,
            start: self.start,
            end: other.end.max(self.end),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Diagnostic {
    pub message: String,
    pub span: Span,
    /// Short text printed under the highlighted code.
    pub label: String,
    pub help: Option<String>,
    /// Silent diagnostics are follow-on errors caused by one already reported.
    pub silent: bool,
}

impl Diagnostic {
    pub fn new(span: Span, message: impl Into<String>) -> Diagnostic {
        Diagnostic {
            message: message.into(),
            span,
            label: String::new(),
            help: None,
            silent: false,
        }
    }

    pub fn silent(span: Span) -> Diagnostic {
        let mut diagnostic = Diagnostic::new(span, "");
        diagnostic.silent = true;
        diagnostic
    }

    pub fn label(mut self, label: impl Into<String>) -> Diagnostic {
        self.label = label.into();
        self
    }

    pub fn help(mut self, help: impl Into<String>) -> Diagnostic {
        self.help = Some(help.into());
        self
    }
}

pub struct SourceFile {
    pub path: String,
    pub text: String,
}

#[derive(Default)]
pub struct SourceMap {
    pub files: Vec<SourceFile>,
}

impl SourceMap {
    pub fn add(&mut self, path: String, text: String) -> u32 {
        self.files.push(SourceFile { path, text });
        (self.files.len() - 1) as u32
    }

    /// One-based line and column of a position.
    pub fn line_column(&self, file: u32, offset: u32) -> (usize, usize) {
        let text = &self.files[file as usize].text;
        let mut offset = (offset as usize).min(text.len());
        while !text.is_char_boundary(offset) {
            offset -= 1;
        }
        let before = &text[..offset];
        let line = before.matches('\n').count() + 1;
        let line_start = before.rfind('\n').map_or(0, |index| index + 1);
        let column = before[line_start..].chars().count() + 1;
        (line, column)
    }

    /// A location such as `main.zolt:3:14`, used in runtime panics.
    pub fn describe(&self, span: Span) -> String {
        let (line, column) = self.line_column(span.file, span.start);
        format!("{}:{}:{}", self.files[span.file as usize].path, line, column)
    }

    pub fn render(&self, diagnostic: &Diagnostic, color: bool) -> String {
        let paint = |code: &str, text: &str| {
            if color {
                format!("\x1b[{code}m{text}\x1b[0m")
            } else {
                text.to_string()
            }
        };

        let file = &self.files[diagnostic.span.file as usize];
        let (line, column) = self.line_column(diagnostic.span.file, diagnostic.span.start);
        let line_text = file.text.lines().nth(line - 1).unwrap_or("");
        let gutter = " ".repeat(line.to_string().len());

        let span_text_end = (diagnostic.span.end as usize).min(file.text.len());
        let span_text_start = (diagnostic.span.start as usize).min(span_text_end);
        let highlighted = file
            .text
            .get(span_text_start..span_text_end)
            .unwrap_or("")
            .lines()
            .next()
            .unwrap_or("");
        let width = highlighted.chars().count().max(1);

        // Tabs are kept in the padding so the carets line up in any terminal.
        let padding: String = line_text
            .chars()
            .take(column - 1)
            .map(|character| if character == '\t' { '\t' } else { ' ' })
            .collect();

        let mut output = String::new();
        let _ = writeln!(
            output,
            "{}{}",
            paint("1;31", "error"),
            paint("1", &format!(": {}", diagnostic.message))
        );
        let _ = writeln!(
            output,
            "{gutter}{} {}:{line}:{column}",
            paint("34", "-->"),
            file.path
        );
        let _ = writeln!(output, "{gutter} {}", paint("34", "|"));
        let _ = writeln!(
            output,
            "{} {} {line_text}",
            paint("34", &line.to_string()),
            paint("34", "|")
        );
        let underline = format!("{} {}", "^".repeat(width), diagnostic.label);
        let _ = writeln!(
            output,
            "{gutter} {} {padding}{}",
            paint("34", "|"),
            paint("1;31", underline.trim_end())
        );
        if let Some(help) = &diagnostic.help {
            let _ = writeln!(output, "{gutter} {} {help}", paint("36", "help:"));
        }
        output
    }
}

/// Finds the closest known name to a misspelled one.
pub fn closest_name<'a>(name: &str, candidates: impl Iterator<Item = &'a str>) -> Option<String> {
    let limit = (name.chars().count() / 3).max(1);
    candidates
        .filter(|candidate| *candidate != name)
        .map(|candidate| (edit_distance(name, candidate), candidate))
        .filter(|(distance, _)| *distance <= limit)
        .min()
        .map(|(_, candidate)| candidate.to_string())
}

fn edit_distance(left: &str, right: &str) -> usize {
    let right: Vec<char> = right.chars().collect();
    let mut row: Vec<usize> = (0..=right.len()).collect();
    for (i, left_char) in left.chars().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, right_char) in right.iter().enumerate() {
            let substitute = diagonal + usize::from(left_char != *right_char);
            diagonal = row[j + 1];
            row[j + 1] = substitute.min(row[j] + 1).min(diagonal + 1);
        }
    }
    row[right.len()]
}
