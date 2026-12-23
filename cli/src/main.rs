//! The `zolt` command.

mod packages;
#[cfg(windows)]
mod windows;

use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::{exit, Command};
use zolt_compiler::codegen::{compile_to_memory, compile_to_object, Entry};
use zolt_compiler::diagnostics::SourceMap;
use zolt_compiler::files::show_path;
use zolt_compiler::{check_file, Checked};

const USAGE: &str = "\
Zolt, a small fast language

Usage:
  zolt run <file> [arguments]   Compile in memory and run right away
  zolt build <file> [-o name]   Make a standalone program
  zolt check <file>             Look for mistakes without running
  zolt test [file or folder]    Run `test` blocks
  zolt fmt [files or folders]   Tidy up spacing; add --check to only look
  zolt new <name>               Start a project
  zolt add <git address>        Install a package
  zolt install                  Install everything listed in zolt.json";

fn main() {
    std::panic::set_hook(Box::new(|details| {
        eprintln!("Zolt itself crashed. That is a bug in Zolt, not in your code.\n{details}");
        exit(101)
    }));

    #[cfg(windows)]
    zolt_runtime::platform::enable_colors();

    // Deeply nested code needs more stack than the default.
    let compiler = std::thread::Builder::new()
        .stack_size(256 * 1024 * 1024)
        .spawn(run_command)
        .expect("a thread can be started");
    if let Ok(action) = compiler.join() {
        action();
    }
}

/// What is left to do on the main thread once compiling is finished.
type Action = Box<dyn FnOnce() + Send>;

fn run_command() -> Action {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let rest = arguments.get(1..).unwrap_or(&[]);
    match arguments.first().map(String::as_str) {
        Some("run") => return run(rest),
        Some("build") => build(rest),
        Some("check") => check(rest),
        Some("test") => test(rest),
        Some("fmt") => format_files(rest),
        Some("new") => packages::new_project(rest),
        Some("add") => packages::add(rest),
        Some("install") => packages::install(),
        // Used by `zolt test` to run each test in a process of its own.
        Some("run-one-test") => return run_one_test(rest),
        Some("version" | "--version" | "-v") => {
            println!("zolt {}", env!("CARGO_PKG_VERSION"));
        }
        Some("help" | "--help" | "-h") | None => println!("{USAGE}"),
        // `zolt main.zolt` is short for `zolt run main.zolt`.
        Some(file) if file.ends_with(".zolt") => return run(&arguments),
        Some(other) => fail(&format!("there is no command called `{other}`\n\n{USAGE}")),
    }
    Box::new(|| {})
}

fn fail(message: &str) -> ! {
    eprintln!("{message}");
    exit(1)
}

fn file_argument<'a>(arguments: &'a [String], command: &str) -> &'a Path {
    match arguments.first() {
        Some(file) => Path::new(file),
        None => fail(&format!("which file? Try `zolt {command} main.zolt`")),
    }
}

/// Checks a file, printing any mistakes and stopping if there are some.
fn load(path: &Path) -> (Checked, SourceMap) {
    match check_file(path) {
        Ok(loaded) => loaded,
        Err(failure) => {
            let color = std::io::stderr().is_terminal();
            for diagnostic in &failure.diagnostics {
                eprintln!("{}", failure.sources.render(diagnostic, color));
            }
            let count = failure.diagnostics.len();
            if count > 1 {
                eprintln!("found {count} mistakes");
            }
            exit(1)
        }
    }
}

fn require_main(checked: &Checked, path: &Path) {
    if checked.program.main.is_none() {
        fail(&format!(
            "{} has no `main` function, so there is nothing to run",
            path.display()
        ));
    }
}

// ----- run -----

fn run(arguments: &[String]) -> Action {
    let path = file_argument(arguments, "run");
    let (checked, sources) = load(path);
    require_main(&checked, path);
    start(checked, sources, Entry::Main, arguments[1..].to_vec())
}

fn start(checked: Checked, sources: SourceMap, entry: Entry, arguments: Vec<String>) -> Action {
    let symbols = zolt_runtime::symbols();
    let loaded = compile_to_memory(&checked.program, &checked.types, &sources, entry, &symbols);
    let entry = loaded.entry as usize;
    let globals = loaded.globals as usize;
    let count = loaded.global_count as i64;
    Box::new(move || unsafe {
        zolt_runtime::system::ARGUMENTS = Some(arguments);
        let entry: extern "C" fn() = std::mem::transmute(entry);
        zolt_runtime::tasks::zolt_start(entry, globals as *const u64, count)
    })
}

// ----- build -----

fn build(arguments: &[String]) {
    let mut output = None;
    let mut file = None;
    let mut remaining = arguments.iter();
    while let Some(argument) = remaining.next() {
        if argument == "-o" {
            match remaining.next() {
                Some(name) => output = Some(PathBuf::from(name)),
                None => fail("`-o` needs a name after it, like `-o my-app`"),
            }
        } else if argument.starts_with('-') {
            fail(&format!("`zolt build` has no option called `{argument}`"));
        } else if file.is_some() {
            fail("`zolt build` takes one file; it finds the ones it imports by itself");
        } else {
            file = Some(argument.clone());
        }
    }
    let file: Vec<String> = file.into_iter().collect();
    let path = file_argument(&file, "build");
    let mut output =
        output.unwrap_or_else(|| PathBuf::from(path.file_stem().unwrap_or_default()));
    if cfg!(windows) && output.extension().is_none() {
        output.set_extension("exe");
    }

    let (checked, sources) = load(path);
    require_main(&checked, path);
    check_output(&output, path);
    let object = compile_to_object(&checked.program, &checked.types, &sources, Entry::Main);
    link(&object, &output);
    let size = std::fs::metadata(&output).map_or(0, |info| info.len());
    println!("built {} ({} KB)", show_path(&output), size / 1024);
}

/// Stops before a program is written somewhere it shouldn't be.
fn check_output(output: &Path, source: &Path) {
    let name = show_path(output);
    if output.is_dir() {
        fail(&format!("{name} is a folder; pick another name with `-o`"));
    }
    let is_source = match (output.canonicalize(), source.canonicalize()) {
        (Ok(output), Ok(source)) => output == source,
        _ => false,
    };
    if is_source || output.extension().is_some_and(|extension| extension == "zolt") {
        fail(&format!(
            "the program would replace the code in {name}; pick another name with `-o`"
        ));
    }
    if let Some(folder) = output.parent() {
        if !folder.as_os_str().is_empty() && !folder.is_dir() {
            fail(&format!("the folder {} doesn't exist", show_path(folder)));
        }
    }
}

/// Windows has no linker, so programs are put together without one.
#[cfg(windows)]
fn link(object: &[u8], output: &Path) {
    let launcher_path = find_part("zolt_launcher.exe");
    let launcher = match std::fs::read(&launcher_path) {
        Ok(launcher) => launcher,
        Err(error) => fail(&format!("could not read {}: {error}", show_path(&launcher_path))),
    };
    let program = match windows::link(&launcher, object) {
        Ok(program) => program,
        Err(problem) => fail(&format!("building failed: {problem}")),
    };
    if let Err(error) = std::fs::write(output, program) {
        fail(&format!("could not write {}: {error}", show_path(output)));
    }
}

#[cfg(not(windows))]
fn link(object: &[u8], output: &Path) {
    let runtime = find_part("libzolt_runtime.a");
    let object_path = std::env::temp_dir().join(format!("zolt-{}.o", std::process::id()));
    if let Err(error) = std::fs::write(&object_path, object) {
        fail(&format!("could not write {}: {error}", object_path.display()));
    }
    let mut command = Command::new("cc");
    command.arg(&object_path).arg(&runtime).arg("-o").arg(output);
    if cfg!(target_os = "macos") {
        command.args(["-Wl,-dead_strip", "-Wl,-x"]);
    } else {
        command.args(["-Wl,--gc-sections", "-s", "-lpthread", "-ldl", "-lm"]);
    }
    let result = command.output();
    let _ = std::fs::remove_file(&object_path);
    match result {
        Ok(result) if result.status.success() => {}
        Ok(result) => fail(&format!(
            "linking failed:\n{}",
            String::from_utf8_lossy(&result.stderr)
        )),
        Err(_) => fail(
            "`zolt build` needs a C linker. On a Mac, install one with \
             `xcode-select --install`; on Linux, install `gcc`.",
        ),
    }
}

/// The parts that programs are built from sit next to the `zolt` program, or
/// in `../lib`.
fn find_part(name: &str) -> PathBuf {
    let program = std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .unwrap_or_default();
    let folder = program.parent().unwrap_or(Path::new("."));
    for candidate in [folder.join(name), folder.join("../lib").join(name)] {
        if candidate.is_file() {
            return candidate;
        }
    }
    fail(&format!("could not find {name} next to the zolt program"))
}

// ----- check -----

fn check(arguments: &[String]) {
    // Editors ask for output that is easy to read for programs.
    if arguments.iter().any(|argument| argument == "--json") {
        let files: Vec<String> = arguments
            .iter()
            .filter(|argument| *argument != "--json")
            .cloned()
            .collect();
        return check_as_json(file_argument(&files, "check"));
    }
    load(file_argument(arguments, "check"));
    println!("no mistakes found");
}

/// Prints one JSON object per mistake and line.
fn check_as_json(path: &Path) {
    let Err(failure) = check_file(path) else {
        return;
    };
    for diagnostic in &failure.diagnostics {
        let span = diagnostic.span;
        let file = &failure.sources.files[span.file as usize].path;
        let (line, column) = failure.sources.line_column(span.file, span.start);
        let (end_line, end_column) = failure.sources.line_column(span.file, span.end);
        println!(
            "{{\"file\":{},\"line\":{line},\"column\":{column},\"endLine\":{end_line},\"endColumn\":{end_column},\"message\":{},\"help\":{}}}",
            quote_json(file),
            quote_json(&diagnostic.message),
            quote_json(diagnostic.help.as_deref().unwrap_or(""))
        );
    }
}

fn quote_json(text: &str) -> String {
    let mut output = String::from("\"");
    for character in text.chars() {
        match character {
            '"' => output.push_str("\\\""),
            '\\' => output.push_str("\\\\"),
            '\n' => output.push_str("\\n"),
            character if (character as u32) < 32 => {
                output.push_str(&format!("\\u{:04x}", character as u32));
            }
            character => output.push(character),
        }
    }
    output.push('"');
    output
}

// ----- fmt -----

fn format_files(arguments: &[String]) {
    use std::io::Read;
    // `zolt fmt -` tidies standard input, for editors.
    if arguments.iter().any(|argument| argument == "-") {
        let mut text = String::new();
        if std::io::stdin().read_to_string(&mut text).is_err() {
            fail("the input isn't valid UTF-8 text");
        }
        match zolt_compiler::format::format(&text) {
            Ok(formatted) => print!("{formatted}"),
            Err(diagnostic) => fail(&diagnostic.message),
        }
        return;
    }

    let only_check = arguments.iter().any(|argument| argument == "--check");
    let mut files = Vec::new();
    for target in arguments.iter().filter(|argument| *argument != "--check") {
        collect_files(Path::new(target), &mut files);
    }
    if arguments.len() == usize::from(only_check) {
        collect_files(Path::new("."), &mut files);
    }
    let mut problems = 0;
    for file in files {
        let text = match std::fs::read_to_string(&file) {
            Ok(text) => text,
            Err(error) => fail(&format!("{}: {error}", show_path(&file))),
        };
        match zolt_compiler::format::format(&text) {
            Ok(formatted) if formatted == text => {}
            Ok(_) if only_check => {
                println!("{} needs tidying", show_path(&file));
                problems += 1;
            }
            Ok(formatted) => {
                if let Err(error) = std::fs::write(&file, formatted) {
                    fail(&format!("{}: {error}", show_path(&file)));
                }
                println!("tidied {}", show_path(&file));
            }
            Err(diagnostic) => {
                let mut sources = SourceMap::default();
                sources.add(show_path(&file).to_string(), text);
                eprintln!("{}", sources.render(&diagnostic, std::io::stderr().is_terminal()));
                problems += 1;
            }
        }
    }
    if problems > 0 {
        exit(1);
    }
}

// ----- test -----

fn collect_files(path: &Path, files: &mut Vec<PathBuf>) {
    if path.is_file() {
        files.push(path.to_path_buf());
        return;
    }
    let Ok(entries) = std::fs::read_dir(path) else {
        fail(&format!("{} doesn't exist", path.display()));
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
    paths.sort();
    for path in paths {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        if name.starts_with('.') || name == zolt_compiler::PACKAGES {
            continue;
        }
        if path.is_dir() {
            collect_files(&path, files);
        } else if path.extension().is_some_and(|extension| extension == "zolt") {
            files.push(path);
        }
    }
}

fn test(arguments: &[String]) {
    let target = arguments.first().map_or(".", String::as_str);
    let mut files = Vec::new();
    collect_files(Path::new(target), &mut files);

    let mut jobs = Vec::new();
    for file in files {
        let has_tests = std::fs::read_to_string(&file)
            .is_ok_and(|text| text.lines().any(|line| line.starts_with("test \"")));
        if !has_tests {
            continue;
        }
        let (checked, _) = load(&file);
        for (index, (name, _)) in checked.program.tests.iter().enumerate() {
            jobs.push((file.clone(), index, name.clone()));
        }
    }
    if jobs.is_empty() {
        println!("no tests found");
        return;
    }

    let workers = std::thread::available_parallelism().map_or(4, |count| count.get());
    let program = std::env::current_exe().expect("the zolt program has a path");
    let mut failed = 0;
    for group in jobs.chunks(workers) {
        let running: Vec<_> = group
            .iter()
            .map(|(file, index, _)| {
                Command::new(&program)
                    .arg("run-one-test")
                    .arg(file)
                    .arg(index.to_string())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped())
                    .spawn()
                    .expect("a test can be started")
            })
            .collect();
        for ((file, _, name), child) in group.iter().zip(running) {
            let output = child.wait_with_output().expect("a test can be waited for");
            if output.status.success() {
                println!("  pass  {name}");
                continue;
            }
            failed += 1;
            println!("  FAIL  {name}  ({})", show_path(&file));
            for text in [output.stdout, output.stderr] {
                for line in String::from_utf8_lossy(&text).lines() {
                    println!("        {line}");
                }
            }
        }
    }
    println!("\n{} passed, {failed} failed", jobs.len() - failed);
    if failed > 0 {
        exit(1);
    }
}

fn run_one_test(arguments: &[String]) -> Action {
    let path = file_argument(arguments, "test");
    let index = arguments.get(1).and_then(|text| text.parse().ok()).unwrap_or(0);
    let (checked, sources) = load(path);
    start(checked, sources, Entry::Test(index), Vec::new())
}
