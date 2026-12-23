# Zolt

[![Test](https://github.com/x7/zolt/actions/workflows/test.yml/badge.svg)](https://github.com/x7/zolt/actions/workflows/test.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

A small, fast programming language. It has static types, but you rarely have to
write them. Programs compile to machine code, start right away, and can be
built into a single file that runs on its own.

```zolt
import http

fn main() -> void! {
    print("open http://localhost:8080")
    try http.serve(8080, (request) => {
        const name = request.query["name"] ?? "stranger"
        return http.text("hello {name}")
    })
}
```

- **One tool.** `zolt` runs, builds, checks, tests and formats code, and
  installs packages.
- **No null and no hidden errors.** A value that may be missing and a function
  that can fail both say so in their type.
- **Tasks and channels** for doing many things at once, without `async`.
- **Useful from the start.** Web servers and clients with https, JSON, files
  and networking are built in.
- **Written in itself, too.** `selfhost` has a Zolt compiler in Zolt that can
  compile itself.

Zolt runs on macOS, Linux and Windows. This is an early version: the language
can still change.

## Install

There are no downloads yet, so you build it yourself. That needs
[Rust](https://rustup.rs) and a C compiler.

```sh
git clone https://github.com/x7/zolt
cd zolt
./install.sh       # macOS and Linux
.\install.ps1      # Windows, in PowerShell
```

It installs to `.zolt` in your home folder and tells you how to add that to
your `PATH`. Then try it:

```sh
zolt new my-app
zolt run my-app/main.zolt
```

`zolt build` needs a C compiler on macOS (`xcode-select --install`) and Linux
(`gcc`). On Windows it doesn't need anything.

## Use

```
zolt run main.zolt      compile in memory and run right away
zolt build main.zolt    make a standalone program
zolt check main.zolt    look for mistakes without running
zolt test               run `test` blocks
zolt fmt                tidy up spacing
zolt new my-app         start a project
zolt add <git address>  install a package
```

## The language

Variables that change use `let`, others use `const`. Values go in text with
`{ }`.

```zolt
struct User {
    name: string
    age: int = 18

    fn greet(self) -> string {
        return "hi, I'm {self.name}"
    }
}

fn main() {
    const users = [User { name: "Sam", age: 24 }, User { name: "Kim" }]
    let total = 0
    for user in users {
        total += user.age
    }
    print(users[0].greet(), total)
    print(users.filter((user) => user.age > 20).map((user) => user.name))

    const ages = {"sam": 24}
    ages["kim"] = 18
    print(ages["kim"] ?? 0)
}
```

There is no null. Something that may be missing has a type like `User?`, and
something that can fail has a type like `int!`. Both have to be dealt with.

```zolt
enum Shape {
    circle(float)
    rect(float, float)
}

fn area(shape: Shape) -> float {
    return match shape {
        circle(r) => 3.14 * r * r
        rect(width, height) => width * height
    }
}

fn parse_age(text: string) -> int! {
    const age = try text.to_int().or_error("\"{text}\" isn't a number")
    if age < 0 {
        return error("nobody is that young")
    }
    return age
}

fn main() {
    print(area(Shape.rect(2, 3)))
    match parse_age("12x") {
        ok(age) => print(age)
        err(reason) => print("sorry: {reason}")
    }
    print(parse_age("30") ?? 0)
}

test "ages can't be negative" {
    assert(parse_age("-1").is_err())
}
```

`spawn` starts a task. Tasks are cheap, take turns on one thread, and talk
through channels.

```zolt
import http

fn main() {
    const sizes = channel<string>()
    const pages = ["https://example.com", "https://www.wikipedia.org"]
    for page in pages {
        spawn {
            match http.get(page) {
                ok(response) => sizes.send("{page}: {response.body.len()} bytes")
                err(reason) => sizes.send("{page}: {reason}")
            }
        }
    }
    for _ in pages {
        print(sizes.recv() ?? "")
    }
}
```

A mistake like an index that is out of range stops the program and says where
it happened. `attempt` keeps that to one part of it:

```zolt
fn main() {
    const items = [1, 2, 3]
    print(attempt(() => items[7]) ?? 0)
}
```

## The library

| Module   | What it is for                                              |
| -------- | ----------------------------------------------------------- |
| `fs`     | files and folders                                           |
| `http`   | web servers and clients, with https                         |
| `json`   | reading and writing JSON                                    |
| `math`   | roots, logarithms, angles                                   |
| `net`    | TCP connections, plain or encrypted                         |
| `os`     | arguments, environment, other programs                      |
| `random` | random numbers for games and tests, not for passwords       |
| `time`   | the time, and measuring how long things take                |

Each one is a readable file in [`std`](std).

Fetching JSON:

```zolt
import http
import json

fn main() -> void! {
    const response = try http.get("https://jsonplaceholder.typicode.com/users/1")
    const user = try json.parse(response.body)
    print(json.pretty(user))
}
```

## Speed

Processor time in seconds, so lower is better. This is the best of three runs
on an Apple M4, with Node 24 and `clang -O2`.

| Program                       | Zolt | Node | C    |
| ----------------------------- | ---- | ---- | ---- |
| `fib`: calling functions      | 0.98 | 1.68 | 0.54 |
| `nbody`: decimal numbers      | 0.25 | 0.29 | 0.15 |
| `trees`: creating objects     | 0.32 | 0.51 | 0.44 |
| `sieve`: arrays               | 0.30 | 0.46 | 0.20 |
| `words`: text and maps        | 0.54 | 1.32 |      |

These are small programs, and real ones can turn out differently. Run
`benchmarks/run.sh` to try it on your computer.

## Web servers

The server in `http` handles these things by itself:

- When a handler crashes, that request gets a 500 answer and the rest goes on.
  A crash in a task that the handler started with `spawn` still ends the
  program, unless that task uses `attempt`.
- Clients that are too slow are cut off, and so are requests that are too big
  (64 KB of headers, 16 MB of body).
- `http.serve` only accepts requests from the same computer. To accept others,
  use `net.listen_on("0.0.0.0", port)` with `http.serve_on`, or
  `http.serve_secure` for https.

`ZOLT_MAX_MEMORY` limits how many megabytes a program can use.

On Windows, a function that calls itself forever always ends the program, even
inside `attempt`.

## Working on Zolt

`cargo build --release && cargo test --release` builds everything and runs the
tests. The compiler is in `compiler`, the library that every program contains
is in `runtime`, and the command is in `cli`. `selfhost` has a second compiler,
written in Zolt, that can compile itself.

`editors/vscode` has an extension for VS Code with colors, mistakes and
formatting.

## License

MIT, see [LICENSE](LICENSE).
