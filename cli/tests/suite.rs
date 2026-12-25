//! Runs every program under `tests/` and compares what it prints with the
//! `.out` file next to it.
//!
//! Set `ZOLT_BLESS=1` to write the current output to those files instead.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const TIME_LIMIT: Duration = Duration::from_secs(60);
const ZOLT: &str = env!("CARGO_BIN_EXE_zolt");

fn tests_folder() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests")
}

fn programs(folder: &str) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(tests_folder().join(folder))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "zolt"))
        .map(|path| format!("{folder}/{}", path.file_name().unwrap().to_string_lossy()))
        .collect();
    names.sort();
    names
}

/// Runs a command, stopping it if it takes too long.
fn finish(command: &mut Command, label: &str) -> Output {
    let mut child = command
        .current_dir(tests_folder())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Read on other threads so that a full pipe can't block the program.
    let read = |mut pipe: Box<dyn std::io::Read + Send>| {
        std::thread::spawn(move || {
            let mut contents = Vec::new();
            pipe.read_to_end(&mut contents).unwrap();
            contents
        })
    };
    let stdout = read(Box::new(child.stdout.take().unwrap()));
    let stderr = read(Box::new(child.stderr.take().unwrap()));
    let start = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if start.elapsed() > TIME_LIMIT {
            child.kill().unwrap();
            panic!("{label} took too long");
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    Output {
        status,
        stdout: stdout.join().unwrap(),
        stderr: stderr.join().unwrap(),
    }
}

/// Compares output with the `.out` file and describes any difference.
fn compare(name: &str, output: &Output) -> Option<String> {
    let mut found = String::from_utf8_lossy(&output.stdout).into_owned();
    found.push_str(&String::from_utf8_lossy(&output.stderr));
    if !output.status.success() {
        match output.status.code() {
            Some(code) => found.push_str(&format!("exit {code}\n")),
            None => found.push_str("crashed\n"),
        }
    }
    let path = tests_folder().join(name).with_extension("out");
    if std::env::var_os("ZOLT_BLESS").is_some() {
        std::fs::write(&path, &found).unwrap();
        return None;
    }
    let expected = std::fs::read_to_string(&path).unwrap_or_default();
    if found == expected {
        return None;
    }
    let line = found
        .lines()
        .zip(expected.lines())
        .position(|(found, expected)| found != expected)
        .unwrap_or_else(|| found.lines().count().min(expected.lines().count()));
    Some(format!(
        "{name}, line {}:\n  expected: {}\n  found:    {}",
        line + 1,
        expected.lines().nth(line).unwrap_or("<end>"),
        found.lines().nth(line).unwrap_or("<end>")
    ))
}

/// Runs all programs on a few threads and reports every failure together.
fn run_all(names: Vec<String>, run: impl Fn(&str) -> Output + Sync) {
    let next = AtomicUsize::new(0);
    let failures = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..3 {
            scope.spawn(|| loop {
                let index = next.fetch_add(1, Ordering::Relaxed);
                let Some(name) = names.get(index) else { break };
                if let Some(failure) = compare(name, &run(name)) {
                    failures.lock().unwrap().push(failure);
                }
            });
        }
    });
    let failures = failures.into_inner().unwrap();
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}

#[test]
fn programs_run_in_memory() {
    run_all(programs("programs"), |name| {
        finish(
            Command::new(ZOLT).args(["run", name]).env("ZOLT_VERIFY", "1"),
            name,
        )
    });
}

#[test]
fn programs_run_without_optimizations() {
    run_all(programs("programs"), |name| {
        finish(
            Command::new(ZOLT).args(["run", name]).env("ZOLT_NO_OPTIMIZE", "1"),
            name,
        )
    });
}

#[test]
fn programs_survive_constant_garbage_collection() {
    run_all(programs("programs"), |name| {
        finish(
            Command::new(ZOLT).args(["run", name]).env("ZOLT_GC_STRESS", "3000"),
            name,
        )
    });
}

#[test]
fn programs_build_to_standalone_files() {
    let folder = std::env::temp_dir().join(format!("zolt-suite-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    run_all(programs("programs"), |name| {
        let target = folder.join(name.replace('/', "-")).with_extension("exe");
        let build = finish(
            Command::new(ZOLT).args(["build", name, "-o"]).arg(&target),
            name,
        );
        if !build.status.success() {
            return build;
        }
        finish(&mut Command::new(&target), name)
    });
    std::fs::remove_dir_all(&folder).unwrap();
}

#[test]
fn panics_explain_themselves() {
    run_all(programs("panics"), |name| {
        finish(Command::new(ZOLT).args(["run", name]), name)
    });
}

#[test]
fn mistakes_are_reported() {
    run_all(programs("errors"), |name| {
        finish(Command::new(ZOLT).args(["check", name]), name)
    });
}

/// An empty folder that is removed again at the end of a test.
struct TemporaryFolder(PathBuf);

impl TemporaryFolder {
    fn new(name: &str) -> TemporaryFolder {
        let path = std::env::temp_dir().join(format!("zolt-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        TemporaryFolder(path)
    }

    fn write(&self, name: &str, contents: &str) {
        let path = self.0.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }

    /// Runs a command in here and returns everything it printed.
    fn run(&self, folder: &str, program: &str, arguments: &[&str]) -> String {
        let output = Command::new(program)
            .args(arguments)
            .current_dir(self.0.join(folder))
            .output()
            .unwrap();
        let mut found = String::from_utf8(output.stdout).unwrap();
        found.push_str(&String::from_utf8(output.stderr).unwrap());
        found
    }
}

impl Drop for TemporaryFolder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The compiler written in Zolt has to be able to compile itself, and the
/// result has to behave the same as the compiler that it came from.
#[test]
fn the_zolt_compiler_compiles_itself() {
    let has_gcc = || Command::new("gcc").arg("--version").output().is_ok();
    if cfg!(target_env = "msvc") || (cfg!(windows) && !has_gcc()) {
        eprintln!("skipped: on Windows this needs gcc, and Rust for gcc");
        return;
    }
    let folder = TemporaryFolder::new("bootstrap");
    let home = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().to_path_buf();
    let source = home.join("selfhost/main.zolt");
    let source = source.to_str().unwrap();
    let runtime = Path::new(ZOLT).with_file_name("libzolt_runtime.a");
    let stage = |number: usize| folder.0.join(format!("stage{number}"));
    let compile = |compiler: &Path, file: &str, target: &Path| {
        let mut command = Command::new(compiler);
        command.arg(file).arg(target);
        command.env("ZOLT_HOME", &home).env("ZOLT_RUNTIME", &runtime);
        finish(&mut command, file)
    };

    let built = finish(
        Command::new(ZOLT).args(["build", source, "-o"]).arg(stage(1)),
        source,
    );
    assert!(built.status.success(), "{}", String::from_utf8_lossy(&built.stderr));
    for number in [1, 2] {
        let built = compile(&stage(number), source, &stage(number + 1));
        assert!(built.status.success(), "{}", String::from_utf8_lossy(&built.stderr));
    }
    let written = |number: usize| std::fs::read(folder.0.join(format!("stage{number}.c"))).unwrap();
    assert!(written(2) == written(3), "the compiler changes when it compiles itself");

    let mut names = programs("programs");
    names.extend(programs("panics"));
    run_all(names, |name| {
        let target = folder.0.join(name.replace('/', "-"));
        let built = compile(&stage(3), name, &target);
        if !built.status.success() {
            return built;
        }
        finish(&mut Command::new(&target), name)
    });
    for name in programs("errors") {
        let built = compile(&stage(3), &name, &folder.0.join("mistake"));
        assert_eq!(built.status.code(), Some(1), "{name} was accepted");
    }
}

#[test]
fn formatting_tidies_files() {
    let folder = TemporaryFolder::new("format");
    run_all(programs("format"), |name| {
        let copy = folder.0.join(Path::new(name).file_name().unwrap());
        std::fs::copy(tests_folder().join(name), &copy).unwrap();
        let formatted = finish(Command::new(ZOLT).arg("fmt").arg(&copy), name);
        assert!(formatted.status.success(), "{}", String::from_utf8_lossy(&formatted.stderr));
        let formatted = Output {
            stderr: Vec::new(),
            ..formatted
        };
        // Doing it again must not change anything.
        let again = finish(Command::new(ZOLT).args(["fmt", "--check"]).arg(&copy), name);
        assert!(again.status.success(), "{name} changes when it is formatted twice");
        Output {
            stdout: std::fs::read(&copy).unwrap(),
            ..formatted
        }
    });
}

#[test]
fn our_own_code_is_tidy() {
    let folders = ["../std", "../selfhost", "../examples", "../benchmarks", "programs"];
    let output = finish(
        Command::new(ZOLT).args(["fmt", "--check"]).args(folders),
        "zolt fmt --check",
    );
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stdout));
}

#[test]
fn projects_can_use_packages_and_tests() {
    let folder = TemporaryFolder::new("project");
    folder.write("colors/codes.zolt", "fn wrap(code: int, text: string) -> string {\n    return \"<{code}>{text}\"\n}\n");
    folder.write("colors/main.zolt", "import \"./codes.zolt\"\n\nfn red(text: string) -> string {\n    return codes.wrap(31, text)\n}\n");
    folder.run("colors", "git", &["init", "-q"]);
    folder.run("colors", "git", &["add", "."]);
    folder.run(
        "colors",
        "git",
        &["-c", "user.name=test", "-c", "user.email=test@localhost", "commit", "-qm", "first"],
    );

    folder.run("", ZOLT, &["new", "app"]);
    assert_eq!(folder.run("app", ZOLT, &["run", "main.zolt"]), "hello from Zolt\n");
    let added = folder.run("app", ZOLT, &["add", "../colors"]);
    assert!(added.starts_with("added colors at "), "{added}");
    folder.write("app/main.zolt", "import \"colors\"\n\nfn main() {\n    print(colors.red(\"hi\"))\n}\n\ntest \"works\" {\n    assert(colors.red(\"a\") == \"<31>a\")\n}\n\ntest \"breaks\" {\n    assert(1 + 1 == 3)\n}\n");
    assert_eq!(folder.run("app", ZOLT, &["run", "main.zolt"]), "<31>hi\n");

    // A fresh copy of the project gets the same packages back.
    std::fs::remove_dir_all(folder.0.join("app/zolt_packages")).unwrap();
    let missing = folder.run("app", ZOLT, &["run", "main.zolt"]);
    assert!(missing.contains("no module called `colors`"), "{missing}");
    folder.run("app", ZOLT, &["install"]);
    assert_eq!(folder.run("app", ZOLT, &["run", "main.zolt"]), "<31>hi\n");

    let tested = folder.run("app", ZOLT, &["test"]);
    assert!(tested.contains("pass  works"), "{tested}");
    assert!(tested.contains("FAIL  breaks"), "{tested}");
    assert!(tested.contains("1 passed, 1 failed"), "{tested}");

    folder.write("app/main.zolt", "fn main() {\n    print(missing)\n}\n");
    let checked = folder.run("app", ZOLT, &["check", "--json", "main.zolt"]);
    assert!(checked.contains("\"line\":2,\"column\":11"), "{checked}");
}

/// Files written on Windows may have an invisible mark at the start and
/// `\r\n` at the end of every line.
#[test]
fn windows_line_endings_work() {
    let folder = TemporaryFolder::new("lines");
    folder.write(
        "main.zolt",
        "\u{FEFF}// A comment\r\nfn main() {\r\n  print(\"one\r\ntwo\".len())\r\n    let x = [1][3]\r\n}\r\n",
    );
    let found = folder.run("", ZOLT, &["run", "main.zolt"]);
    assert_eq!(
        found,
        "7\npanic: index 3 is out of range for an array of length 1\n  at main.zolt:5:13\n"
    );
    folder.run("", ZOLT, &["fmt", "main.zolt"]);
    let formatted = std::fs::read_to_string(folder.0.join("main.zolt")).unwrap();
    assert_eq!(
        formatted,
        "// A comment\r\nfn main() {\r\n    print(\"one\r\ntwo\".len())\r\n    let x = [1][3]\r\n}\r\n"
    );
}

/// A web server and its visitors, talking over https.
#[test]
fn encryption_works() {
    let trusted = finish(
        Command::new(ZOLT)
            .args(["run", "network/secure.zolt"])
            .env("SSL_CERT_FILE", "certificates/authority.pem"),
        "secure.zolt",
    );
    if let Some(problem) = compare("network/secure.zolt", &trusted) {
        panic!("{problem}");
    }
    // Without that file, nobody vouches for the certificate.
    let untrusted = finish(
        Command::new(ZOLT)
            .args(["run", "network/secure.zolt", "untrusted"])
            .env_remove("SSL_CERT_FILE"),
        "secure.zolt",
    );
    assert_eq!(
        String::from_utf8_lossy(&untrusted.stdout),
        "err(\"the certificate isn't from a trusted authority\")\n"
    );
}

#[test]
fn building_never_replaces_code() {
    let folder = TemporaryFolder::new("replace");
    let code = "fn main() {\n    print(1)\n}\n";
    folder.write("code.txt", code);
    folder.write("main.zolt", code);
    folder.write("taken.zolt", code);
    folder.write("taken/file", "");
    // Windows adds an ending to the name.
    folder.write("taken.exe/file", "");
    let expect = |arguments: &[&str], wanted: &str| {
        let found = folder.run("", ZOLT, arguments);
        assert!(found.contains(wanted), "{arguments:?}: {found}");
    };
    expect(&["build", "code.txt", "-o", "code.txt"], "would replace the code");
    expect(&["build", "main.zolt", "-o", "taken.zolt"], "would replace the code");
    expect(&["build", "taken.zolt", "-o", "taken"], "is a folder");
    expect(&["build", "main.zolt", "-o", "missing/main"], "missing doesn't exist");
    expect(&["build", "main.zolt", "-o"], "needs a name");
    expect(&["build", "main.zolt", "--fast"], "no option called `--fast`");
    for name in ["code.txt", "main.zolt", "taken.zolt"] {
        assert_eq!(std::fs::read_to_string(folder.0.join(name)).unwrap(), code);
    }
}

/// Windows can't tell whether a full stack is safe to give up on.
#[cfg(unix)]
#[test]
fn full_stacks_can_be_survived() {
    let folder = TemporaryFolder::new("stack");
    folder.write(
        "main.zolt",
        "fn count(n: int) -> int {
    return count(n + 1) + 1
}

fn join(n: int) -> string {
    return \"{n}\" + join(n + 1)
}

fn main() {
    let failed = 0
    for _ in 0..50 {
        if attempt(() => count(0)).is_err() && attempt(() => join(0)).is_err() {
            failed += 1
        }
    }
    print(failed, attempt(() => count(0)))
}
",
    );
    let expected = "50 err(\"stack overflow: a function probably calls itself forever\")\n";
    assert_eq!(folder.run("", ZOLT, &["run", "main.zolt"]), expected);
    folder.run("", ZOLT, &["build", "main.zolt", "-o", "main"]);
    let program = folder.0.join("main");
    assert_eq!(folder.run("", program.to_str().unwrap(), &[]), expected);
}

#[test]
fn memory_can_be_limited() {
    let folder = TemporaryFolder::new("limit");
    folder.write(
        "main.zolt",
        "fn fill() -> int {
    let kept: [[int]] = []
    while true {
        kept.push([1, 2, 3])
    }
    return kept.len()
}

fn main() {
    print(attempt(fill), attempt(() => \"x\".repeat(100000000).len()))
    // Garbage doesn't count, and what the crash left behind is garbage.
    let total = 0
    for i in 0..3000 {
        total += \"x\".repeat(1000000 + i).len()
    }
    print(total)
}
",
    );
    let output = Command::new(ZOLT)
        .args(["run", "main.zolt"])
        .current_dir(&folder.0)
        .env("ZOLT_MAX_MEMORY", "50")
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "err(\"out of memory\") err(\"out of memory\")\n3004498500\n"
    );
}

/// Small things leave gaps between them that bigger ones don't fit in. That
/// must not count as being out of memory while there is garbage to collect.
#[test]
fn gaps_in_memory_are_not_the_end() {
    let folder = TemporaryFolder::new("gaps");
    folder.write(
        "main.zolt",
        "fn main() {
    const recent: [string] = []
    let total = 0
    for i in 0..3000 {
        for n in 0..200 {
            const text = \"{i} {n}\"
            if n == 0 {
                recent.push(text)
            }
        }
        if recent.len() > 1000 {
            recent.remove(0)
        }
        total += \"x\".repeat(100000).len()
    }
    print(recent.len(), total)
}
",
    );
    let output = Command::new(ZOLT)
        .args(["run", "main.zolt"])
        .current_dir(&folder.0)
        .env("ZOLT_MAX_MEMORY", "50")
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&output.stderr), "");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "1000 300000000\n");
}

/// Waiting for input doesn't hold up other tasks.
#[test]
fn input_arrives_line_by_line() {
    use std::io::{Read, Write};
    let folder = TemporaryFolder::new("input");
    folder.write(
        "main.zolt",
        "import os

fn main() {
    print(input(\"\"), input(\"\"))
    spawn {
        sleep(20)
        eprint(\"meanwhile\")
    }
    print(input(\"\"), input(\"\"))
    print(os.read_input().len())
}
",
    );
    let mut child = Command::new(ZOLT)
        .args(["run", "main.zolt"])
        .current_dir(&folder.0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(b"one\r\n\ntw").unwrap();
    // This only appears if the other task runs during the third `input`.
    let mut heard = [0; 9];
    child.stderr.take().unwrap().read_exact(&mut heard).unwrap();
    assert_eq!(&heard, b"meanwhile");
    stdin.write_all(b"o\nthree\n").unwrap();
    stdin.write_all(&vec![b'x'; 200_000]).unwrap();
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "one \ntwo three\n200000\n"
    );
}

/// Everything that looks like a whole program in the readme has to be right.
#[test]
fn the_readme_is_right() {
    let folder = TemporaryFolder::new("readme");
    let readme = std::fs::read_to_string(tests_folder().join("../README.md")).unwrap();
    let readme = readme.replace("\r\n", "\n");
    let examples: Vec<&str> = readme
        .split("```zolt\n")
        .skip(1)
        .map(|rest| rest.split("```").next().unwrap())
        .collect();
    assert!(examples.len() >= 5);
    for example in examples {
        folder.write("main.zolt", example);
        let checked = folder.run("", ZOLT, &["check", "main.zolt"]);
        assert_eq!(checked, "no mistakes found\n", "in this example:\n{example}");
        let tidy = folder.run("", ZOLT, &["fmt", "--check", "main.zolt"]);
        assert_eq!(tidy, "", "in this example:\n{example}");
    }
}
