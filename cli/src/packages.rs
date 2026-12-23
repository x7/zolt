//! Projects and packages.
//!
//! A project lists its packages in `zolt.json`:
//!
//! ```json
//! {
//!   "name": "my-app",
//!   "packages": {
//!     "colors": { "git": "https://github.com/someone/colors", "commit": "1a2b..." }
//!   }
//! }
//! ```
//!
//! Each one is a git repository, checked out at that exact commit in
//! `zolt_packages/<name>` and imported with `import "<name>"`.

use crate::{fail, quote_json};
use std::path::Path;
use std::process::Command;
use zolt_compiler::files::full_path;
use zolt_compiler::PACKAGES;

const MANIFEST: &str = "zolt.json";

struct Package {
    name: String,
    git: String,
    commit: String,
}

struct Manifest {
    name: String,
    packages: Vec<Package>,
}

// ----- Commands -----

pub fn new_project(arguments: &[String]) {
    let Some(name) = arguments.first() else {
        fail("what should it be called? Try `zolt new my-app`");
    };
    if name.starts_with('-') {
        fail(&format!("`{name}` can't be used as a name"));
    }
    let folder = Path::new(name);
    if folder.exists() {
        fail(&format!("{name} already exists"));
    }
    let manifest = Manifest {
        name: folder
            .file_name()
            .map_or(name.clone(), |name| name.to_string_lossy().into_owned()),
        packages: Vec::new(),
    };
    let main = "fn main() {\n    print(\"hello from Zolt\")\n}\n";
    let written = std::fs::create_dir_all(folder)
        .and_then(|_| std::fs::write(folder.join("main.zolt"), main))
        .and_then(|_| std::fs::write(folder.join(MANIFEST), manifest.write()))
        .and_then(|_| std::fs::write(folder.join(".gitignore"), format!("{PACKAGES}/\n")));
    if let Err(error) = written {
        fail(&format!("could not create {name}: {error}"));
    }
    println!("created {name}\n\n  cd {name}\n  zolt run main.zolt");
}

pub fn add(arguments: &[String]) {
    let Some(address) = arguments.first() else {
        fail("which package? Try `zolt add https://github.com/someone/package`");
    };
    let address = full_address(address);
    let name = package_name(&address);
    let mut manifest = read_manifest();

    let commit = fetch(&name, &address, None);
    manifest.packages.retain(|package| package.name != name);
    manifest.packages.push(Package {
        name: name.clone(),
        git: address,
        commit: commit.clone(),
    });
    manifest.packages.sort_by(|a, b| a.name.cmp(&b.name));
    if let Err(error) = std::fs::write(MANIFEST, manifest.write()) {
        fail(&format!("could not write {MANIFEST}: {error}"));
    }
    println!("added {name} at {}\n\n  import \"{name}\"", short(&commit));
}

pub fn install() {
    let manifest = read_manifest();
    for package in &manifest.packages {
        fetch(&package.name, &package.git, Some(&package.commit));
        println!("installed {} at {}", package.name, short(&package.commit));
    }
    if manifest.packages.is_empty() {
        println!("{MANIFEST} doesn't list any packages");
    }
}

// ----- Fetching -----

/// `github.com/a/b` is short for the full https address.
fn full_address(address: &str) -> String {
    let is_local = Path::new(address).exists();
    if address.starts_with('-') {
        fail(&format!("`{address}` isn't a git address"));
    }
    if is_local {
        return full_path(Path::new(address))
            .map_or(address.to_string(), |path| path.display().to_string());
    }
    if address.starts_with('.') || address.starts_with('/') {
        fail(&format!("{address} doesn't exist"));
    }
    if address.contains("://") || address.contains('@') {
        address.to_string()
    } else {
        format!("https://{address}")
    }
}

fn package_name(address: &str) -> String {
    let slashes = ['/', '\\'];
    let last = address.trim_end_matches(slashes).rsplit(slashes).next().unwrap_or("");
    let name = last.trim_end_matches(".git").to_string();
    if !is_safe_name(&name) {
        fail(&format!("can't work out a package name from {address}"));
    }
    name
}

/// Names become folders, so they must not reach outside `zolt_packages`.
fn is_safe_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && name
            .chars()
            .all(|character| character.is_alphanumeric() || "-_.".contains(character))
}

fn git(arguments: &[&str], folder: Option<&Path>) -> Result<String, String> {
    let mut command = Command::new("git");
    if let Some(folder) = folder {
        command.arg("-C").arg(folder);
    }
    match command.args(arguments).output() {
        Ok(output) if output.status.success() => {
            Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
        }
        Ok(output) => Err(String::from_utf8_lossy(&output.stderr).trim().to_string()),
        Err(_) => Err("packages need git, which isn't installed".to_string()),
    }
}

/// Downloads a package and gives back the commit it ended up at.
fn fetch(name: &str, address: &str, commit: Option<&str>) -> String {
    let target = Path::new(PACKAGES).join(name);
    let current = git(&["rev-parse", "HEAD"], Some(&target));
    if target.join(".git").exists() && commit.is_some() && current.as_deref().ok() == commit {
        return commit.unwrap().to_string();
    }

    // Download next to the old version, and only replace it once that worked.
    let fresh = Path::new(PACKAGES).join(format!(".{name}.new"));
    let _ = std::fs::remove_dir_all(&fresh);
    if let Err(error) = std::fs::create_dir_all(PACKAGES) {
        fail(&format!("could not create {PACKAGES}: {error}"));
    }
    let fresh_text = fresh.display().to_string();
    let result = git(&["clone", "--quiet", "--", address, &fresh_text], None)
        .and_then(|_| match commit {
            Some(commit) => git(&["checkout", "--quiet", "--detach", commit], Some(&fresh)),
            None => Ok(String::new()),
        })
        .and_then(|_| git(&["rev-parse", "HEAD"], Some(&fresh)));
    let commit = match result {
        Ok(commit) => commit,
        Err(error) => {
            let _ = std::fs::remove_dir_all(&fresh);
            fail(&format!("could not install {name}: {error}"));
        }
    };
    let _ = std::fs::remove_dir_all(&target);
    if let Err(error) = std::fs::rename(&fresh, &target) {
        fail(&format!("could not install {name}: {error}"));
    }
    commit
}

fn short(commit: &str) -> &str {
    commit.get(..8).unwrap_or(commit)
}

// ----- The manifest -----

impl Manifest {
    fn write(&self) -> String {
        let mut output = format!("{{\n  \"name\": {},\n  \"packages\": {{", quote_json(&self.name));
        for (index, package) in self.packages.iter().enumerate() {
            output.push_str(if index == 0 { "\n" } else { ",\n" });
            output.push_str(&format!(
                "    {}: {{ \"git\": {}, \"commit\": {} }}",
                quote_json(&package.name),
                quote_json(&package.git),
                quote_json(&package.commit)
            ));
        }
        output.push_str(if self.packages.is_empty() { "}\n}\n" } else { "\n  }\n}\n" });
        output
    }
}

fn read_manifest() -> Manifest {
    let Ok(text) = std::fs::read_to_string(MANIFEST) else {
        fail(&format!(
            "there is no {MANIFEST} here; start a project with `zolt new <name>`"
        ));
    };
    match parse_manifest(&text) {
        Some(manifest) => manifest,
        None => fail(&format!("{MANIFEST} doesn't look right")),
    }
}

fn parse_manifest(text: &str) -> Option<Manifest> {
    let mut reader = Reader {
        rest: text.trim(),
    };
    let mut manifest = Manifest {
        name: String::new(),
        packages: Vec::new(),
    };
    reader.object(|reader, key| {
        match key.as_str() {
            "name" => manifest.name = reader.string()?,
            "packages" => reader.object(|reader, name| {
                let mut package = Package {
                    name,
                    git: String::new(),
                    commit: String::new(),
                };
                reader.object(|reader, key| {
                    let value = reader.string()?;
                    match key.as_str() {
                        "git" => package.git = value,
                        "commit" => package.commit = value,
                        _ => {}
                    }
                    Some(())
                })?;
                let is_commit = package.commit.len() >= 7
                    && package.commit.chars().all(|digit| digit.is_ascii_hexdigit());
                if !is_safe_name(&package.name) || package.git.starts_with('-') || !is_commit {
                    return None;
                }
                manifest.packages.push(package);
                Some(())
            })?,
            _ => {
                reader.string()?;
            }
        }
        Some(())
    })?;
    reader.rest.is_empty().then_some(manifest)
}

/// Reads the small part of JSON that a manifest uses: objects and strings.
struct Reader<'a> {
    rest: &'a str,
}

impl Reader<'_> {
    fn eat(&mut self, symbol: char) -> Option<()> {
        self.rest = self.rest.trim_start().strip_prefix(symbol)?.trim_start();
        Some(())
    }

    fn string(&mut self) -> Option<String> {
        self.rest = self.rest.trim_start().strip_prefix('"')?;
        let mut output = String::new();
        let mut characters = self.rest.char_indices();
        while let Some((index, character)) = characters.next() {
            match character {
                '"' => {
                    self.rest = self.rest[index + 1..].trim_start();
                    return Some(output);
                }
                '\\' => output.push(match characters.next()?.1 {
                    'n' => '\n',
                    't' => '\t',
                    'u' => return None,
                    other => other,
                }),
                _ => output.push(character),
            }
        }
        None
    }

    fn object(
        &mut self,
        mut entry: impl FnMut(&mut Self, String) -> Option<()>,
    ) -> Option<()> {
        self.eat('{')?;
        if self.eat('}').is_some() {
            return Some(());
        }
        loop {
            let key = self.string()?;
            self.eat(':')?;
            entry(self, key)?;
            if self.eat(',').is_none() {
                return self.eat('}');
            }
        }
    }
}
