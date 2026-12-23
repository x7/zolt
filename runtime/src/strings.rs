//! String operations.

use crate::arrays::{zolt_array_new, zolt_array_push};
use crate::values::{boxed, bytes, format, new_string, new_string_with, text, Array, Str, Type};
use std::ptr;

/// Collects the pieces of an interpolated string.
static mut BUILDER: Vec<u8> = Vec::new();

fn builder() -> &'static mut Vec<u8> {
    unsafe { &mut *ptr::addr_of_mut!(BUILDER) }
}

/// Drops the pieces of a string that a crashed task was working on.
pub fn forget_unfinished() {
    builder().clear();
}

#[no_mangle]
pub extern "C" fn zolt_build_string(string: Str) {
    builder().extend_from_slice(bytes(string));
}

#[no_mangle]
pub extern "C" fn zolt_build_value(value: u64, ty: &Type) {
    format(value, ty, builder(), 0);
}

#[no_mangle]
pub extern "C" fn zolt_build_finish() -> Str {
    let string = new_string(builder());
    builder().clear();
    string
}

/// Prints what has been collected instead of making a string from it.
#[no_mangle]
pub extern "C" fn zolt_build_print() {
    crate::write_output(builder());
    builder().clear();
}

#[no_mangle]
pub extern "C" fn zolt_string_concat(left: Str, right: Str) -> Str {
    let (left, right) = (bytes(left), bytes(right));
    new_string_with(left.len() + right.len(), |target| {
        target[..left.len()].copy_from_slice(left);
        target[left.len()..].copy_from_slice(right);
    })
}

#[no_mangle]
pub extern "C" fn zolt_string_len(string: Str) -> i64 {
    bytes(string).len() as i64
}

#[no_mangle]
pub extern "C" fn zolt_string_byte(string: Str, index: i64) -> i64 {
    match bytes(string).get(index as usize) {
        Some(&byte) => i64::from(byte),
        None => crate::fail(&format!(
            "byte {index} is out of range for a string of length {}",
            bytes(string).len()
        )),
    }
}

fn is_continuation(byte: u8) -> bool {
    byte & 0xC0 == 0x80
}

/// Whether a position isn't in the middle of a character. Bytes that aren't
/// valid text don't belong to any character.
fn is_boundary(contents: &[u8], index: usize) -> bool {
    if index == contents.len() || !is_continuation(contents[index]) {
        return true;
    }
    // Characters have up to four bytes, and the first one says how many.
    for back in 1..=index.min(3) {
        let byte = contents[index - back];
        if is_continuation(byte) {
            continue;
        }
        let length = match byte {
            0xC2..=0xDF => 2,
            0xE0..=0xEF => 3,
            0xF0..=0xF4 => 4,
            _ => 1,
        };
        return back >= length;
    }
    true
}

#[no_mangle]
pub extern "C" fn zolt_string_slice(string: Str, start: i64, end: i64) -> Str {
    let contents = bytes(string);
    let end = end.clamp(0, contents.len() as i64) as usize;
    let start = start.clamp(0, end as i64) as usize;
    if !is_boundary(contents, start) || !is_boundary(contents, end) {
        crate::fail("this slice would cut a character in half");
    }
    new_string(&contents[start..end])
}

/// Like slicing, but this may cut characters in half.
#[no_mangle]
pub extern "C" fn zolt_string_slice_bytes(string: Str, start: i64, end: i64) -> Str {
    let contents = bytes(string);
    let end = end.clamp(0, contents.len() as i64) as usize;
    let start = start.clamp(0, end as i64) as usize;
    new_string(&contents[start..end])
}

fn find(contents: &[u8], wanted: &[u8]) -> Option<usize> {
    memchr::memmem::find(contents, wanted)
}

/// Position of a substring at or after `from`, or -1.
#[no_mangle]
pub extern "C" fn zolt_string_find(string: Str, wanted: Str, from: i64) -> i64 {
    let contents = bytes(string);
    let from = from.clamp(0, contents.len() as i64) as usize;
    find(&contents[from..], bytes(wanted)).map_or(-1, |index| (from + index) as i64)
}

#[no_mangle]
pub extern "C" fn zolt_string_starts_with(string: Str, prefix: Str) -> i64 {
    i64::from(bytes(string).starts_with(bytes(prefix)))
}

#[no_mangle]
pub extern "C" fn zolt_string_ends_with(string: Str, suffix: Str) -> i64 {
    i64::from(bytes(string).ends_with(bytes(suffix)))
}

#[no_mangle]
pub extern "C" fn zolt_string_split(string: Str, separator: Str) -> *mut Array {
    let separator = bytes(separator);
    if separator.is_empty() {
        return zolt_string_chars(string);
    }
    let parts = zolt_array_new(0, 1);
    let mut rest = bytes(string);
    unsafe {
        while let Some(index) = find(rest, separator) {
            zolt_array_push(&mut *parts, new_string(&rest[..index]) as u64);
            rest = &rest[index + separator.len()..];
        }
        zolt_array_push(&mut *parts, new_string(rest) as u64);
    }
    parts
}

#[no_mangle]
pub extern "C" fn zolt_string_chars(string: Str) -> *mut Array {
    let contents = bytes(string);
    let parts = zolt_array_new(contents.len() as i64, 1);
    let mut start = 0;
    while start < contents.len() {
        let mut end = start + 1;
        while !is_boundary(contents, end) {
            end += 1;
        }
        unsafe { zolt_array_push(&mut *parts, new_string(&contents[start..end]) as u64) };
        start = end;
    }
    parts
}

/// Unicode code points.
#[no_mangle]
pub extern "C" fn zolt_string_codes(string: Str) -> *mut Array {
    let contents = text(string);
    let codes = zolt_array_new(contents.len() as i64, 0);
    for character in contents.chars() {
        unsafe { zolt_array_push(&mut *codes, character as u64) };
    }
    codes
}

#[no_mangle]
pub extern "C" fn zolt_string_from_codes(codes: &Array) -> Str {
    let contents: String = codes
        .items()
        .iter()
        .map(|&code| char::from_u32(code as u32).unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect();
    new_string(contents.as_bytes())
}

#[no_mangle]
pub extern "C" fn zolt_string_from_bytes(items: &Array) -> Str {
    let contents: Vec<u8> = items.items().iter().map(|&byte| byte as u8).collect();
    new_string(&contents)
}

#[no_mangle]
pub extern "C" fn zolt_string_trim(string: Str) -> Str {
    new_string(bytes(string).trim_ascii())
}

#[no_mangle]
pub extern "C" fn zolt_string_trim_start(string: Str) -> Str {
    new_string(bytes(string).trim_ascii_start())
}

#[no_mangle]
pub extern "C" fn zolt_string_trim_end(string: Str) -> Str {
    new_string(bytes(string).trim_ascii_end())
}

#[no_mangle]
pub extern "C" fn zolt_string_upper(string: Str) -> Str {
    new_string(text(string).to_uppercase().as_bytes())
}

#[no_mangle]
pub extern "C" fn zolt_string_lower(string: Str) -> Str {
    new_string(text(string).to_lowercase().as_bytes())
}

#[no_mangle]
pub extern "C" fn zolt_string_replace(string: Str, from: Str, to: Str) -> Str {
    let (from, to) = (bytes(from), bytes(to));
    if from.is_empty() {
        return string;
    }
    // Counting first avoids making a second copy of the result.
    let count = memchr::memmem::find_iter(bytes(string), from).count();
    let kept = bytes(string).len() - count * from.len();
    new_string_with(kept.saturating_add(count.saturating_mul(to.len())), |target| {
        let mut target = target;
        let mut add = |part: &[u8]| {
            let (start, rest) = std::mem::take(&mut target).split_at_mut(part.len());
            start.copy_from_slice(part);
            target = rest;
        };
        let mut rest = bytes(string);
        while let Some(index) = find(rest, from) {
            add(&rest[..index]);
            add(to);
            rest = &rest[index + from.len()..];
        }
        add(rest);
    })
}

#[no_mangle]
pub extern "C" fn zolt_string_repeat(string: Str, count: i64) -> Str {
    let part = bytes(string);
    if part.is_empty() {
        return string;
    }
    new_string_with(part.len().saturating_mul(count.max(0) as usize), |target| {
        for place in target.chunks_exact_mut(part.len()) {
            place.copy_from_slice(part);
        }
    })
}

#[no_mangle]
pub extern "C" fn zolt_string_join(parts: &Array, separator: Str) -> Str {
    let separator = bytes(separator);
    let parts = parts.items();
    let gaps = parts.len().saturating_sub(1) * separator.len();
    let length: usize = parts.iter().map(|&part| bytes(part as Str).len()).sum();
    new_string_with(length + gaps, |target| {
        let mut position = 0;
        for (index, &part) in parts.iter().enumerate() {
            if index > 0 {
                target[position..position + separator.len()].copy_from_slice(separator);
                position += separator.len();
            }
            let part = bytes(part as Str);
            target[position..position + part.len()].copy_from_slice(part);
            position += part.len();
        }
    })
}

#[no_mangle]
pub extern "C" fn zolt_string_to_int(string: Str) -> *const u64 {
    match text(string).trim().parse::<i64>() {
        Ok(value) => boxed(value as u64),
        Err(_) => ptr::null(),
    }
}

#[no_mangle]
pub extern "C" fn zolt_string_to_float(string: Str) -> *const u64 {
    match text(string).trim().parse::<f64>() {
        Ok(value) => boxed(value.to_bits()),
        Err(_) => ptr::null(),
    }
}

/// Formats a float with a fixed number of decimals.
#[no_mangle]
pub extern "C" fn zolt_float_fixed(value: f64, decimals: i64) -> Str {
    let decimals = decimals.clamp(0, 100) as usize;
    new_string(format!("{value:.decimals$}").as_bytes())
}

#[no_mangle]
pub extern "C" fn zolt_int_to_base(value: i64, base: i64) -> Str {
    if !(2..=36).contains(&base) {
        crate::fail("the base has to be between 2 and 36");
    }
    let mut digits = Vec::new();
    let mut rest = value.unsigned_abs();
    loop {
        let digit = (rest % base as u64) as u8;
        digits.push(if digit < 10 { b'0' + digit } else { b'a' + digit - 10 });
        rest /= base as u64;
        if rest == 0 {
            break;
        }
    }
    if value < 0 {
        digits.push(b'-');
    }
    digits.reverse();
    new_string(&digits)
}
