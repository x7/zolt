//! The start of every program that `zolt build` makes on Windows.
//!
//! Windows doesn't come with a linker. So instead of linking, `zolt build`
//! copies this program, adds the compiled code to it, and fills in
//! `PROGRAM.main`. See `windows.rs` in the command line program.

use zolt_runtime::{Symbol, SYMBOLS};

#[repr(C)]
struct Program {
    /// How `zolt build` finds this in the file.
    marker: [u8; 16],
    symbols: *const Symbol,
    symbol_count: usize,
    main: Option<extern "C" fn(i32, usize) -> i32>,
}

#[used]
static mut PROGRAM: Program = Program {
    marker: *b"zolt launcher 01",
    symbols: SYMBOLS.as_ptr(),
    symbol_count: SYMBOLS.len(),
    main: None,
};

fn main() {
    // The compiler can't know that this changes after it is done.
    let program = unsafe { std::ptr::read_volatile(&raw const PROGRAM) };
    match program.main {
        Some(main) => std::process::exit(main(0, 0)),
        None => eprintln!("this is a part of Zolt, used by `zolt build`"),
    }
}
