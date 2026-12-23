//! The Zolt compiler.
//!
//! source → lexer → parser → checker → typed program → Cranelift → machine code

pub mod ast;
pub mod checker;
pub mod codegen;
pub mod diagnostics;
pub mod files;
pub mod format;
pub mod ir;
pub mod lexer;
pub mod optimize;
pub mod parser;
pub mod types;

use checker::LoadedModule;
use diagnostics::{Diagnostic, SourceMap};
use files::{full_path, read_source, show_path};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Where `zolt add` puts packages, next to `zolt.json`.
pub const PACKAGES: &str = "zolt_packages";

const STANDARD_MODULES: &[(&str, &str)] = &[
    ("prelude", include_str!("../../std/prelude.zolt")),
    ("fs", include_str!("../../std/fs.zolt")),
    ("http", include_str!("../../std/http.zolt")),
    ("json", include_str!("../../std/json.zolt")),
    ("math", include_str!("../../std/math.zolt")),
    ("net", include_str!("../../std/net.zolt")),
    ("os", include_str!("../../std/os.zolt")),
    ("random", include_str!("../../std/random.zolt")),
    ("time", include_str!("../../std/time.zolt")),
];

pub fn is_standard_module(name: &str) -> bool {
    name != "prelude" && STANDARD_MODULES.iter().any(|(known, _)| *known == name)
}

/// A checked program that is ready to be turned into machine code.
pub struct Checked {
    pub program: ir::Program,
    pub types: types::TypeTable,
}

pub struct Failure {
    pub sources: SourceMap,
    pub diagnostics: Vec<Diagnostic>,
}

/// Loads a file and everything it imports, and checks it all.
pub fn check_file(path: &Path) -> Result<(Checked, SourceMap), Failure> {
    let mut loader = Loader::default();
    let loaded = loader.load_all(path);
    let sources = std::mem::take(&mut loader.sources);
    if let Err(diagnostic) = loaded {
        return Err(Failure {
            sources,
            diagnostics: vec![diagnostic],
        });
    }
    let modules = loader.modules.into_iter().map(|module| module.unwrap()).collect();
    match checker::check(modules, loader.entry) {
        Ok((mut program, types)) => {
            if std::env::var_os("ZOLT_NO_OPTIMIZE").is_none() {
                optimize::optimize(&mut program, &types);
            }
            Ok((Checked { program, types }, sources))
        }
        Err(diagnostics) => Err(Failure {
            sources,
            diagnostics,
        }),
    }
}

#[derive(Default)]
struct Loader {
    sources: SourceMap,
    /// Filled in after a module's imports, so that globals in imported
    /// modules are set up first.
    modules: Vec<Option<LoadedModule>>,
    order: Vec<usize>,
    known: HashMap<PathBuf, usize>,
    entry: usize,
}

impl Loader {
    fn load_all(&mut self, path: &Path) -> Result<(), Diagnostic> {
        self.standard("prelude")?;
        let text = match read_source(path) {
            Ok(text) => text,
            Err(error) => {
                let file = self.sources.add(show_path(path), String::new());
                let span = diagnostics::Span {
                    file,
                    ..Default::default()
                };
                return Err(Diagnostic::new(span, describe_read_error(&error)));
            }
        };
        let key = full_path(path).unwrap_or_else(|_| path.to_path_buf());
        self.entry = self.load(key, show_path(path), text, false)?;
        self.sort_modules();
        Ok(())
    }

    fn standard(&mut self, name: &str) -> Result<usize, Diagnostic> {
        let key = PathBuf::from(format!("std:{name}"));
        if let Some(&index) = self.known.get(&key) {
            return Ok(index);
        }
        let text = STANDARD_MODULES
            .iter()
            .find(|(known, _)| *known == name)
            .map(|(_, text)| text.to_string())
            .expect("the caller checks that the module exists");
        self.load(key, format!("std/{name}.zolt"), text, true)
    }

    fn load(
        &mut self,
        key: PathBuf,
        shown_path: String,
        text: String,
        is_library: bool,
    ) -> Result<usize, Diagnostic> {
        let index = self.modules.len();
        self.modules.push(None);
        self.known.insert(key.clone(), index);

        let file = self.sources.add(shown_path.clone(), text.clone());
        let ast = parser::parse_module(&text, file)?;
        let mut imports = Vec::new();
        for import in &ast.imports {
            imports.push(self.import(import, &key, &shown_path)?);
        }
        let name = Path::new(&shown_path)
            .file_stem()
            .map_or(String::new(), |stem| stem.to_string_lossy().into_owned());
        self.modules[index] = Some(LoadedModule {
            name,
            ast,
            imports,
            is_library,
        });
        self.order.push(index);
        Ok(index)
    }

    fn import(
        &mut self,
        import: &ast::Import,
        from: &Path,
        shown_from: &str,
    ) -> Result<usize, Diagnostic> {
        if is_standard_module(&import.path) {
            return self.standard(&import.path);
        }
        let folder = from.parent().unwrap_or(Path::new("."));
        let is_file = import.path.starts_with('.') || import.path.starts_with('/');
        let target = if is_file {
            let mut target = folder.join(&import.path);
            if target.extension().is_none() {
                target.set_extension("zolt");
            }
            target
        } else {
            find_package(folder, &import.path).ok_or_else(|| {
                let known = STANDARD_MODULES.iter().map(|(name, _)| *name);
                let diagnostic = Diagnostic::new(
                    import.span,
                    format!("there is no module called `{}`", import.path),
                );
                match diagnostics::closest_name(&import.path, known) {
                    Some(name) => diagnostic.help(format!("did you mean `{name}`?")),
                    None => diagnostic.help(
                        "install packages with `zolt add`, or import a file with `import \"./name.zolt\"`",
                    ),
                }
            })?
        };

        let key = full_path(&target).unwrap_or_else(|_| target.clone());
        if let Some(&index) = self.known.get(&key) {
            return Ok(index);
        }
        let text = read_source(&target).map_err(|error| {
            Diagnostic::new(
                import.span,
                format!("{}: {}", show_path(&target), describe_read_error(&error)),
            )
        })?;
        let shown_folder = Path::new(shown_from).parent().unwrap_or(Path::new(""));
        let shown = if is_file {
            let relative = import.path.trim_start_matches("./");
            let mut shown = shown_folder.join(relative);
            shown.set_extension("zolt");
            show_path(&shown)
        } else {
            show_path(&target)
        };
        self.load(key, shown, text, !is_file)
    }

    /// Puts imported modules before the ones that import them.
    fn sort_modules(&mut self) {
        let mut position = vec![0; self.modules.len()];
        for (new, &old) in self.order.iter().enumerate() {
            position[old] = new;
        }
        let mut sorted: Vec<Option<LoadedModule>> = Vec::new();
        for &old in &self.order {
            let mut module = self.modules[old].take();
            if let Some(module) = &mut module {
                for import in &mut module.imports {
                    *import = position[*import];
                }
            }
            sorted.push(module);
        }
        self.modules = sorted;
        self.entry = position[self.entry];
    }
}

/// Looks for an installed package in this folder and the ones above it.
fn find_package(folder: &Path, name: &str) -> Option<PathBuf> {
    for folder in folder.ancestors() {
        let package = folder.join(PACKAGES).join(name);
        for file in ["main.zolt", "lib.zolt", "src/main.zolt", "src/lib.zolt"] {
            let candidate = package.join(file);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn describe_read_error(error: &std::io::Error) -> String {
    match error.kind() {
        std::io::ErrorKind::NotFound => "this file doesn't exist".to_string(),
        std::io::ErrorKind::InvalidData => "this file isn't valid UTF-8 text".to_string(),
        _ => format!("this file can't be read: {error}"),
    }
}
