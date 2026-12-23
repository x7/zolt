//! Everything that works differently on each operating system.
//!
//! Both versions offer the same functions: reserving memory, switching
//! between the stacks of tasks, and the few socket operations that the
//! standard library of Rust doesn't have.

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::*;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;

/// What `os.platform()` returns.
pub const NAME: &str = std::env::consts::OS;

const OVERFLOW_MESSAGE: &str = "stack overflow: a function probably calls itself forever";
