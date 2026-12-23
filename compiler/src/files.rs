//! Reading source files, and paths that look the same on every system.

use std::path::{Path, PathBuf};

/// Reads a source file. Editors on Windows may end lines with `\r\n` and put
/// an invisible mark at the start; the compiler never sees either.
pub fn read_source(path: &Path) -> std::io::Result<String> {
    std::fs::read_to_string(path).map(|text| clean_source(&text))
}

pub fn clean_source(text: &str) -> String {
    text.trim_start_matches('\u{FEFF}').replace("\r\n", "\n")
}

/// The full path of a file, without links.
pub fn full_path(path: &Path) -> std::io::Result<PathBuf> {
    let full = std::fs::canonicalize(path)?;
    if cfg!(windows) {
        // Windows answers with `\\?\C:\...`, which many programs don't take.
        let text = full.display().to_string();
        if let Some(short) = text.strip_prefix(r"\\?\") {
            if short.as_bytes().get(1) == Some(&b':') {
                return Ok(PathBuf::from(short));
            }
        }
    }
    Ok(full)
}

/// A path the way messages show it, always with `/`.
pub fn show_path(path: &Path) -> String {
    let text = path.display().to_string();
    if cfg!(windows) {
        text.replace('\\', "/")
    } else {
        text
    }
}
