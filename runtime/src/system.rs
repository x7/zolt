//! Input, files, processes, time and math.

use crate::arrays::{zolt_array_new, zolt_array_push};
use crate::platform;
use crate::values::{bytes, err, from_io, new_string, ok, text, Array, Str};
use std::hash::{BuildHasher, Hasher};
use std::io::{Read, Write};
use std::ptr;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

// ----- Input -----

/// Input that was read but not used yet, and how much of it is used up.
struct Input {
    contents: Vec<u8>,
    used: usize,
    /// Whether a task is waiting for more right now.
    is_reading: bool,
}

static mut INPUT: Input = Input {
    contents: Vec::new(),
    used: 0,
    is_reading: false,
};

fn input() -> &'static mut Input {
    unsafe { &mut *ptr::addr_of_mut!(INPUT) }
}

impl Input {
    fn rest(&self) -> &[u8] {
        &self.contents[self.used..]
    }

    fn take(&mut self, count: usize) -> Str {
        let taken = new_string(&self.rest()[..count]);
        self.used += count;
        taken
    }
}

/// Waits for more input while other tasks run. Returns false at the end.
fn read_more() -> bool {
    if input().is_reading {
        // Another task is on it. See what is there once it is done.
        while input().is_reading {
            crate::tasks::zolt_sleep(5);
        }
        return true;
    }
    input().is_reading = true;
    let read = || {
        let mut chunk = vec![0; 64 * 1024];
        let count = std::io::stdin().lock().read(&mut chunk).unwrap_or(0);
        chunk.truncate(count);
        chunk
    };
    let chunk = crate::tasks::run_elsewhere(read);
    let input = input();
    input.is_reading = false;
    input.contents.drain(..input.used);
    input.used = 0;
    input.contents.extend_from_slice(&chunk);
    !chunk.is_empty()
}

#[no_mangle]
pub extern "C" fn zolt_read_line() -> Str {
    let mut searched = 0;
    loop {
        let rest = input().rest();
        if let Some(position) = memchr::memchr(b'\n', &rest[searched.min(rest.len())..]) {
            let mut end = searched + position;
            if end > 0 && rest[end - 1] == b'\r' {
                end -= 1;
            }
            let after = searched + position + 1;
            let line = new_string(&rest[..end]);
            input().used += after;
            return line;
        }
        searched = rest.len();
        if !read_more() {
            let count = input().rest().len();
            return if count > 0 { input().take(count) } else { ptr::null() };
        }
        // Another task may have used some of it.
        searched = searched.min(input().rest().len());
    }
}

#[no_mangle]
pub extern "C" fn zolt_read_input() -> Str {
    while read_more() {}
    let count = input().rest().len();
    input().take(count)
}

// ----- Files -----

fn path(string: Str) -> String {
    text(string).into_owned()
}

fn string_word(contents: &[u8]) -> u64 {
    new_string(contents) as u64
}

#[no_mangle]
pub extern "C" fn zolt_fs_read(file: Str) -> *const u64 {
    from_io(std::fs::read(path(file)), |contents| string_word(&contents))
}

#[no_mangle]
pub extern "C" fn zolt_fs_write(file: Str, contents: Str) -> *const u64 {
    from_io(std::fs::write(path(file), bytes(contents)), |_| 0)
}

#[no_mangle]
pub extern "C" fn zolt_fs_append(file: Str, contents: Str) -> *const u64 {
    let outcome = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(path(file))
        .and_then(|mut file| file.write_all(bytes(contents)));
    from_io(outcome, |_| 0)
}

#[no_mangle]
pub extern "C" fn zolt_fs_exists(file: Str) -> i64 {
    i64::from(std::path::Path::new(&path(file)).exists())
}

#[no_mangle]
pub extern "C" fn zolt_fs_is_dir(file: Str) -> i64 {
    i64::from(std::path::Path::new(&path(file)).is_dir())
}

#[no_mangle]
pub extern "C" fn zolt_fs_remove(file: Str) -> *const u64 {
    from_io(std::fs::remove_file(path(file)), |_| 0)
}

#[no_mangle]
pub extern "C" fn zolt_fs_make_dir(directory: Str) -> *const u64 {
    from_io(std::fs::create_dir_all(path(directory)), |_| 0)
}

#[no_mangle]
pub extern "C" fn zolt_fs_list(directory: Str) -> *const u64 {
    let entries = std::fs::read_dir(path(directory)).and_then(|entries| {
        entries
            .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
            .collect::<std::io::Result<Vec<String>>>()
    });
    from_io(entries, |mut names| {
        names.sort();
        string_array(&names) as u64
    })
}

fn string_array(items: &[String]) -> *mut Array {
    let array = zolt_array_new(items.len() as i64, 1);
    for item in items {
        unsafe { zolt_array_push(&mut *array, string_word(item.as_bytes())) };
    }
    array
}

// ----- Processes -----

/// Arguments for the program itself, set when it runs inside the compiler.
pub static mut ARGUMENTS: Option<Vec<String>> = None;

#[no_mangle]
pub extern "C" fn zolt_os_args() -> *mut Array {
    let arguments = unsafe { (*ptr::addr_of!(ARGUMENTS)).clone() };
    string_array(&arguments.unwrap_or_else(|| {
        std::env::args_os()
            .skip(1)
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect()
    }))
}

#[no_mangle]
pub extern "C" fn zolt_os_env(name: Str) -> Str {
    match std::env::var_os(path(name)) {
        Some(value) => new_string(value.to_string_lossy().as_bytes()),
        None => ptr::null(),
    }
}

/// "macos", "linux" or "windows".
#[no_mangle]
pub extern "C" fn zolt_os_platform() -> Str {
    new_string(platform::NAME.as_bytes())
}

#[no_mangle]
pub extern "C" fn zolt_os_exit(code: i64) {
    crate::exit(code as i32);
}

/// Runs a program and returns its output, or an error if it fails.
#[no_mangle]
pub extern "C" fn zolt_os_run(program: Str, arguments: &Array) -> *const u64 {
    crate::flush();
    let mut command = std::process::Command::new(path(program));
    command.args(arguments.items().iter().map(|&item| path(item as Str)));
    match crate::tasks::run_elsewhere(move || command.output()) {
        Ok(output) if output.status.success() => ok(string_word(&output.stdout)),
        Ok(output) => {
            let details = String::from_utf8_lossy(&output.stderr);
            err(&format!("{} failed: {}", text(program), details.trim()))
        }
        Err(error) => err(&format!(
            "could not run {}: {}",
            text(program),
            crate::values::describe_io_error(&error)
        )),
    }
}

// ----- Time and random numbers -----

#[no_mangle]
pub extern "C" fn zolt_time_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}

/// Milliseconds since the program first asked, for measuring durations.
#[no_mangle]
pub extern "C" fn zolt_time_clock() -> f64 {
    static mut START: Option<Instant> = None;
    let start = unsafe { *(*ptr::addr_of_mut!(START)).get_or_insert_with(Instant::now) };
    start.elapsed().as_secs_f64() * 1000.0
}

/// A number that nobody can guess, from the system.
pub fn random_seed() -> u64 {
    let state = std::collections::hash_map::RandomState::new();
    state.build_hasher().finish() | 1
}

fn next_random() -> u64 {
    static mut STATE: u64 = 0;
    unsafe {
        if STATE == 0 {
            STATE = random_seed();
        }
        STATE = STATE.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut value = STATE;
        value = (value ^ (value >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        value ^ (value >> 31)
    }
}

#[no_mangle]
pub extern "C" fn zolt_random_float() -> f64 {
    (next_random() >> 11) as f64 / (1u64 << 53) as f64
}

#[no_mangle]
pub extern "C" fn zolt_random_int(low: i64, high: i64) -> i64 {
    if high <= low {
        return low;
    }
    let range = high.wrapping_sub(low) as u64;
    low.wrapping_add((next_random() % range) as i64)
}

// ----- Math -----

macro_rules! math {
    ($($name:ident($($argument:ident),*) = $body:expr;)*) => {
        $(
            #[no_mangle]
            pub extern "C" fn $name($($argument: f64),*) -> f64 {
                $body
            }
        )*
    };
}

math! {
    zolt_math_sqrt(x) = x.sqrt();
    zolt_math_pow(x, y) = x.powf(y);
    zolt_math_exp(x) = x.exp();
    zolt_math_log(x) = x.ln();
    zolt_math_log2(x) = x.log2();
    zolt_math_log10(x) = x.log10();
    zolt_math_sin(x) = x.sin();
    zolt_math_cos(x) = x.cos();
    zolt_math_tan(x) = x.tan();
    zolt_math_asin(x) = x.asin();
    zolt_math_acos(x) = x.acos();
    zolt_math_atan(x) = x.atan();
    zolt_math_atan2(y, x) = y.atan2(x);
    zolt_math_floor(x) = x.floor();
    zolt_math_ceil(x) = x.ceil();
    zolt_math_round(x) = x.round();
}

#[no_mangle]
pub extern "C" fn zolt_float_mod(left: f64, right: f64) -> f64 {
    left % right
}
