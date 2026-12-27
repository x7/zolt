//! The library linked into every Zolt program.
//!
//! Functions named `zolt_*` are called by compiled code. All of them run on
//! one thread, which is why plain global state is safe here.

#![allow(clippy::missing_safety_doc, clippy::not_unsafe_ptr_arg_deref)]

pub mod arrays;
pub mod heap;
pub mod maps;
pub mod network;
pub mod platform;
pub mod strings;
pub mod system;
pub mod tasks;
pub mod values;

use std::io::{IsTerminal, Write};
use std::ptr;
use values::{bytes, Str};

const FLUSH_SIZE: usize = 64 * 1024;

static mut OUTPUT: Vec<u8> = Vec::new();

pub fn flush() {
    let output = unsafe { &mut *ptr::addr_of_mut!(OUTPUT) };
    if !output.is_empty() {
        let mut stdout = std::io::stdout().lock();
        let _ = stdout.write_all(output);
        let _ = stdout.flush();
        output.clear();
    }
}

pub fn exit(code: i32) -> ! {
    flush();
    platform::exit(code)
}

/// Reports a mistake in the program. This ends the current task if it was
/// started by `attempt`, and the whole program otherwise.
pub fn fail(message: &str) -> ! {
    if tasks::is_guarded() {
        tasks::give_up(message);
    }
    fail_for_good(message)
}

fn fail_at(message: &str, location: Str) -> ! {
    let location = values::text(location);
    if tasks::is_guarded() {
        tasks::give_up(&format!("{message} (at {location})"));
    }
    fail_for_good(&format!("{message}\n  at {location}"))
}

/// Stops the program, no matter who started the current task.
pub fn fail_for_good(message: &str) -> ! {
    flush();
    eprintln!("panic: {message}");
    exit(101)
}

#[no_mangle]
pub extern "C" fn zolt_print(string: Str) {
    write_output(bytes(string));
}

pub fn write_output(contents: &[u8]) {
    static mut IS_TERMINAL: Option<bool> = None;
    unsafe {
        let output = &mut *ptr::addr_of_mut!(OUTPUT);
        output.extend_from_slice(contents);
        let is_terminal =
            *(*ptr::addr_of_mut!(IS_TERMINAL)).get_or_insert_with(|| std::io::stdout().is_terminal());
        if is_terminal || output.len() >= FLUSH_SIZE {
            flush();
        }
    }
}

#[no_mangle]
pub extern "C" fn zolt_print_error(string: Str) {
    flush();
    let _ = std::io::stderr().write_all(bytes(string));
}

#[no_mangle]
pub extern "C" fn zolt_flush() {
    flush();
}

/// `location` is where in the source the problem happened.
#[no_mangle]
pub extern "C" fn zolt_panic(message: Str, location: Str) {
    fail_at(&values::text(message), location);
}

/// A panic without a known location.
#[no_mangle]
pub extern "C" fn zolt_fail(message: Str) {
    fail(&values::text(message));
}

#[no_mangle]
pub extern "C" fn zolt_panic_index(index: i64, length: i64, location: Str) {
    let message = format!("index {index} is out of range for an array of length {length}");
    fail_at(&message, location);
}

/// Called when `main` returns an error.
#[no_mangle]
pub extern "C" fn zolt_main_failed(message: Str) {
    flush();
    eprintln!("error: {}", values::text(message));
    exit(1);
}

/// A function that compiled code can call.
#[repr(C)]
pub struct Symbol {
    name: *const u8,
    name_length: usize,
    address: *const u8,
}

// Nothing ever writes to these.
unsafe impl Sync for Symbol {}

macro_rules! symbol_table {
    ($($module:ident :: { $($name:ident),* $(,)? })*) => {
        /// Every function compiled code can call. Used for running in memory,
        /// and for building programs on Windows.
        pub static SYMBOLS: &[Symbol] = &[$($(
            Symbol {
                name: stringify!($name).as_ptr(),
                name_length: stringify!($name).len(),
                address: $module::$name as *const u8,
            }
        ),*),*];
    };
}

pub fn symbols() -> Vec<(&'static str, *const u8)> {
    let entry = |symbol: &Symbol| unsafe {
        let name = std::slice::from_raw_parts(symbol.name, symbol.name_length);
        (std::str::from_utf8_unchecked(name), symbol.address)
    };
    SYMBOLS.iter().map(entry).collect()
}

use crate as runtime;

symbol_table! {
    runtime::{
        zolt_print, zolt_print_error, zolt_flush, zolt_fail, zolt_panic, zolt_panic_index,
        zolt_main_failed,
    }
    heap::{ zolt_alloc, zolt_gc_collect, zolt_gc_heap_size }
    tasks::{
        zolt_start, zolt_spawn, zolt_attempt, zolt_sleep, zolt_yield, zolt_channel_new, zolt_channel_send,
        zolt_channel_receive, zolt_channel_taken, zolt_channel_close, zolt_channel_len,
    }
    values::{ zolt_equal, zolt_string_equal, zolt_string_compare }
    maps::{
        zolt_map_new, zolt_map_set, zolt_map_find, zolt_map_next, zolt_map_order_at,
        zolt_map_key_at, zolt_map_value_at, zolt_map_remove, zolt_map_len, zolt_map_clear,
        zolt_map_keys, zolt_map_values,
    }
    arrays::{
        zolt_array_new, zolt_array_push, zolt_array_take_last, zolt_array_insert,
        zolt_array_remove, zolt_array_slice, zolt_array_extend, zolt_array_reverse,
        zolt_array_clear, zolt_array_sort_ints, zolt_array_sort_floats, zolt_array_sort_strings,
    }
    strings::{
        zolt_build_string, zolt_build_value, zolt_build_finish, zolt_build_print,
        zolt_string_concat,
        zolt_string_len, zolt_string_byte, zolt_string_slice, zolt_string_slice_bytes,
        zolt_string_find,
        zolt_string_starts_with, zolt_string_ends_with, zolt_string_split, zolt_string_chars,
        zolt_string_codes, zolt_string_from_codes, zolt_string_from_bytes, zolt_string_trim,
        zolt_string_trim_start, zolt_string_trim_end, zolt_string_upper, zolt_string_lower,
        zolt_string_replace, zolt_string_repeat, zolt_string_join, zolt_string_to_int,
        zolt_string_to_float, zolt_float_fixed, zolt_int_to_base,
    }
    system::{
        zolt_read_line, zolt_read_input, zolt_fs_read, zolt_fs_write, zolt_fs_append,
        zolt_fs_exists, zolt_fs_is_dir, zolt_fs_remove, zolt_fs_make_dir, zolt_fs_list,
        zolt_os_args, zolt_os_platform, zolt_os_env, zolt_os_exit, zolt_os_run, zolt_time_now, zolt_time_clock,
        zolt_random_float, zolt_random_int, zolt_math_sqrt, zolt_math_pow, zolt_math_exp,
        zolt_math_log, zolt_math_log2, zolt_math_log10, zolt_math_sin, zolt_math_cos,
        zolt_math_tan, zolt_math_asin, zolt_math_acos, zolt_math_atan, zolt_math_atan2,
        zolt_math_floor, zolt_math_ceil, zolt_math_round, zolt_float_mod,
    }
    network::{
        zolt_net_listen, zolt_net_listen_secure, zolt_net_port, zolt_net_accept,
        zolt_net_connect, zolt_net_secure, zolt_net_set_timeout, zolt_net_read, zolt_net_write,
        zolt_net_close,
    }
}
