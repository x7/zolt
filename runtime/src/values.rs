//! How Zolt values are laid out in memory, and the operations that work on any
//! type: printing, comparing and hashing.
//!
//! Every value is one 64-bit word. Ints, floats and bools are stored directly;
//! everything else is a pointer.

use crate::heap::allocate;
use crate::maps::Map;
use std::cmp::Ordering;

/// A string is its length followed by its bytes.
pub type Str = *const u64;

pub fn bytes<'a>(string: Str) -> &'a [u8] {
    unsafe { std::slice::from_raw_parts(string.add(1) as *const u8, *string as usize) }
}

pub fn text<'a>(string: Str) -> std::borrow::Cow<'a, str> {
    String::from_utf8_lossy(bytes(string))
}

pub fn new_string_with(length: usize, fill: impl FnOnce(&mut [u8])) -> Str {
    let string = allocate(length.saturating_add(8), false);
    unsafe {
        *string = length as u64;
        fill(std::slice::from_raw_parts_mut(
            string.add(1) as *mut u8,
            length,
        ));
    }
    string
}

pub fn new_string(contents: &[u8]) -> Str {
    new_string_with(contents.len(), |target| target.copy_from_slice(contents))
}

#[repr(C)]
pub struct Array {
    pub length: i64,
    pub capacity: i64,
    pub data: *mut u64,
    /// Whether the items can contain pointers.
    pub scan: i64,
}

impl Array {
    pub fn items(&self) -> &[u64] {
        if self.length == 0 {
            return &[];
        }
        unsafe { std::slice::from_raw_parts(self.data, self.length as usize) }
    }

    pub fn items_mut(&mut self) -> &mut [u64] {
        if self.length == 0 {
            return &mut [];
        }
        unsafe { std::slice::from_raw_parts_mut(self.data, self.length as usize) }
    }
}

// ----- Results and optionals, as returned by runtime functions -----

pub fn ok(value: u64) -> *const u64 {
    result(0, value)
}

pub fn err(message: &str) -> *const u64 {
    let message = new_string(message.as_bytes());
    result(1, message as u64)
}

fn result(tag: u64, payload: u64) -> *const u64 {
    let object = allocate(16, true);
    unsafe {
        *object = tag;
        *object.add(1) = payload;
    }
    object
}

pub fn from_io<T>(outcome: std::io::Result<T>, convert: impl FnOnce(T) -> u64) -> *const u64 {
    match outcome {
        Ok(value) => ok(convert(value)),
        Err(error) => err(&describe_io_error(&error)),
    }
}

pub fn describe_io_error(error: &std::io::Error) -> String {
    use std::io::ErrorKind;
    match error.kind() {
        ErrorKind::NotFound => "no such file or directory".to_string(),
        ErrorKind::PermissionDenied => "permission denied".to_string(),
        ErrorKind::ConnectionRefused => "connection refused".to_string(),
        ErrorKind::AddrInUse => "address already in use".to_string(),
        ErrorKind::UnexpectedEof => "the connection was cut off".to_string(),
        _ => {
            let text = error.to_string();
            match text.find(" (os error") {
                Some(end) => text[..end].to_lowercase(),
                None => text,
            }
        }
    }
}

/// An optional int, float or bool lives in a small box so that none can be
/// the null pointer.
pub fn boxed(value: u64) -> *const u64 {
    let object = allocate(8, false);
    unsafe { *object = value };
    object
}

// ----- Type descriptors -----

/// Describes a type at run time. The compiler emits these as static data.
#[repr(C)]
pub struct Type {
    kind: u64,
    /// Meaning depends on the kind; see `Kind`.
    data: [u64; 0],
}

#[derive(Clone, Copy, PartialEq)]
#[repr(u64)]
#[allow(dead_code)]
pub enum Kind {
    Int = 0,
    Float,
    Bool,
    String,
    /// item type
    Array,
    /// key type, value type
    Map,
    /// inner type, whether it is boxed
    Optional,
    /// value type
    Result,
    /// name, field count, then a name and type per field
    Struct,
    /// name, whether values are plain tags, variant count, then for each
    /// variant a pointer to: name, field count, field types
    Enum,
    Function,
    Channel,
    Void,
}

impl Type {
    fn kind(&self) -> Kind {
        unsafe { std::mem::transmute(self.kind) }
    }

    fn word(&self, index: usize) -> u64 {
        unsafe { *self.data.as_ptr().add(index) }
    }

    fn inner(&self, index: usize) -> &'static Type {
        unsafe { &*(self.word(index) as *const Type) }
    }
}

unsafe fn load(pointer: u64, index: usize) -> u64 {
    *(pointer as *const u64).add(index)
}

// ----- Formatting -----

pub fn format_float(value: f64, output: &mut Vec<u8>) {
    use std::io::Write;
    if value.is_finite() {
        let _ = write!(output, "{value:?}");
    } else if value.is_nan() {
        output.extend_from_slice(b"nan");
    } else {
        output.extend_from_slice(if value > 0.0 { b"inf" } else { b"-inf" });
    }
}

fn format_quoted(string: Str, output: &mut Vec<u8>) {
    output.push(b'"');
    for &byte in bytes(string) {
        match byte {
            b'"' => output.extend_from_slice(b"\\\""),
            b'\\' => output.extend_from_slice(b"\\\\"),
            b'\n' => output.extend_from_slice(b"\\n"),
            b'\t' => output.extend_from_slice(b"\\t"),
            b'\r' => output.extend_from_slice(b"\\r"),
            _ => output.push(byte),
        }
    }
    output.push(b'"');
}

/// Appends a readable version of any value. Strings are quoted when they are
/// inside another value.
pub fn format(value: u64, ty: &Type, output: &mut Vec<u8>, depth: usize) {
    use std::io::Write;
    if depth > 40 {
        output.extend_from_slice(b"...");
        return;
    }
    let deeper = depth + 1;
    unsafe {
        match ty.kind() {
            Kind::Int => {
                let _ = write!(output, "{}", value as i64);
            }
            Kind::Float => format_float(f64::from_bits(value), output),
            Kind::Bool => output.extend_from_slice(if value != 0 { b"true" } else { b"false" }),
            Kind::String if depth == 0 => output.extend_from_slice(bytes(value as Str)),
            Kind::String => format_quoted(value as Str, output),
            Kind::Array => {
                let array = &*(value as *const Array);
                output.push(b'[');
                for (index, &item) in array.items().iter().enumerate() {
                    if index > 0 {
                        output.extend_from_slice(b", ");
                    }
                    format(item, ty.inner(0), output, deeper);
                }
                output.push(b']');
            }
            Kind::Map => {
                let map = &*(value as *const Map);
                output.push(b'{');
                for (index, (key, item)) in map.iter().enumerate() {
                    if index > 0 {
                        output.extend_from_slice(b", ");
                    }
                    format(key, ty.inner(0), output, deeper);
                    output.extend_from_slice(b": ");
                    format(item, ty.inner(1), output, deeper);
                }
                output.push(b'}');
            }
            Kind::Optional if value == 0 => output.extend_from_slice(b"none"),
            Kind::Optional => {
                let inner = if ty.word(1) != 0 { load(value, 0) } else { value };
                format(inner, ty.inner(0), output, depth);
            }
            Kind::Result => {
                let is_error = load(value, 0) != 0;
                output.extend_from_slice(if is_error { b"err(" } else { b"ok(" });
                if is_error {
                    format_quoted(load(value, 1) as Str, output);
                } else {
                    format(load(value, 1), ty.inner(0), output, deeper);
                }
                output.push(b')');
            }
            Kind::Struct => {
                output.extend_from_slice(bytes(ty.word(0) as Str));
                let count = ty.word(1) as usize;
                if count == 0 {
                    output.extend_from_slice(b" {}");
                    return;
                }
                output.extend_from_slice(b" { ");
                for index in 0..count {
                    if index > 0 {
                        output.extend_from_slice(b", ");
                    }
                    output.extend_from_slice(bytes(ty.word(2 + index * 2) as Str));
                    output.extend_from_slice(b": ");
                    format(load(value, index), ty.inner(3 + index * 2), output, deeper);
                }
                output.extend_from_slice(b" }");
            }
            Kind::Enum => {
                let (_, variant) = enum_variant(value, ty);
                output.extend_from_slice(bytes(load(variant, 0) as Str));
                let count = load(variant, 1) as usize;
                if count > 0 {
                    output.push(b'(');
                    for index in 0..count {
                        if index > 0 {
                            output.extend_from_slice(b", ");
                        }
                        let field_type = &*(load(variant, 2 + index) as *const Type);
                        format(load(value, 1 + index), field_type, output, deeper);
                    }
                    output.push(b')');
                }
            }
            Kind::Function => output.extend_from_slice(b"<function>"),
            Kind::Channel => output.extend_from_slice(b"<channel>"),
            Kind::Void => output.extend_from_slice(b"void"),
        }
    }
}

unsafe fn enum_variant(value: u64, ty: &Type) -> (u64, u64) {
    let is_plain_tag = ty.word(1) != 0;
    let tag = if is_plain_tag { value } else { load(value, 0) };
    (tag, ty.word(3 + tag as usize))
}

// ----- Comparing -----

pub fn equal(left: u64, right: u64, ty: &Type) -> bool {
    unsafe {
        match ty.kind() {
            Kind::Float => f64::from_bits(left) == f64::from_bits(right),
            Kind::Int | Kind::Bool | Kind::Function | Kind::Channel => left == right,
            Kind::Void => true,
            _ if left == right => true,
            Kind::String => bytes(left as Str) == bytes(right as Str),
            Kind::Array => {
                let left = (*(left as *const Array)).items();
                let right = (*(right as *const Array)).items();
                left.len() == right.len()
                    && left
                        .iter()
                        .zip(right)
                        .all(|(&left, &right)| equal(left, right, ty.inner(0)))
            }
            Kind::Map => {
                let left = &*(left as *const Map);
                let right = &*(right as *const Map);
                left.length == right.length
                    && left.iter().all(|(key, value)| {
                        right
                            .find(key)
                            .is_some_and(|other| equal(value, other, ty.inner(1)))
                    })
            }
            Kind::Optional => {
                if left == 0 || right == 0 {
                    return false;
                }
                if ty.word(1) != 0 {
                    equal(load(left, 0), load(right, 0), ty.inner(0))
                } else {
                    equal(left, right, ty.inner(0))
                }
            }
            Kind::Result => {
                let is_error = load(left, 0) != 0;
                if is_error != (load(right, 0) != 0) {
                    return false;
                }
                if is_error {
                    bytes(load(left, 1) as Str) == bytes(load(right, 1) as Str)
                } else {
                    equal(load(left, 1), load(right, 1), ty.inner(0))
                }
            }
            Kind::Struct => (0..ty.word(1) as usize)
                .all(|index| equal(load(left, index), load(right, index), ty.inner(3 + index * 2))),
            Kind::Enum => {
                let (left_tag, variant) = enum_variant(left, ty);
                let (right_tag, _) = enum_variant(right, ty);
                if left_tag != right_tag {
                    return false;
                }
                (0..load(variant, 1) as usize).all(|index| {
                    let field_type = &*(load(variant, 2 + index) as *const Type);
                    equal(load(left, 1 + index), load(right, 1 + index), field_type)
                })
            }
        }
    }
}

// ----- Hashing -----

/// Where every hash starts. It is different each time a program runs, so that
/// nobody can prepare keys that all end up in the same place of a map.
static mut SEED: u64 = 0;

pub fn choose_hash_seed() {
    unsafe { SEED = crate::system::random_seed() };
}

fn mix(hash: u64, value: u64) -> u64 {
    let product = (hash ^ value) as u128 * 0x9E37_79B9_7F4A_7C15_u128;
    (product as u64) ^ ((product >> 64) as u64)
}

fn hash_bytes(contents: &[u8]) -> u64 {
    let mut hash = unsafe { SEED } ^ contents.len() as u64;
    let mut chunks = contents.chunks_exact(8);
    for chunk in &mut chunks {
        hash = mix(hash, u64::from_le_bytes(chunk.try_into().unwrap()));
    }
    let mut last = [0; 8];
    last[..chunks.remainder().len()].copy_from_slice(chunks.remainder());
    mix(hash, u64::from_le_bytes(last))
}

pub fn hash(value: u64, ty: &Type) -> u64 {
    unsafe {
        match ty.kind() {
            Kind::String => hash_bytes(bytes(value as Str)),
            // Both zeros are equal, so they must hash the same.
            Kind::Float if f64::from_bits(value) == 0.0 => mix(SEED, 0),
            Kind::Array => {
                let array = &*(value as *const Array);
                array
                    .items()
                    .iter()
                    .fold(SEED, |state, &item| mix(state, hash(item, ty.inner(0))))
            }
            Kind::Optional if value == 0 => SEED,
            Kind::Optional if ty.word(1) != 0 => hash(load(value, 0), ty.inner(0)),
            Kind::Optional => hash(value, ty.inner(0)),
            Kind::Struct => (0..ty.word(1) as usize).fold(SEED, |state, index| {
                mix(state, hash(load(value, index), ty.inner(3 + index * 2)))
            }),
            Kind::Enum => {
                let (tag, variant) = enum_variant(value, ty);
                (0..load(variant, 1) as usize).fold(mix(SEED, tag), |state, index| {
                    let field_type = &*(load(variant, 2 + index) as *const Type);
                    mix(state, hash(load(value, 1 + index), field_type))
                })
            }
            _ => mix(SEED, value),
        }
    }
}

// ----- Entry points for compiled code -----

#[no_mangle]
pub extern "C" fn zolt_equal(left: u64, right: u64, ty: &Type) -> i64 {
    i64::from(equal(left, right, ty))
}

#[no_mangle]
pub extern "C" fn zolt_string_equal(left: Str, right: Str) -> i64 {
    i64::from(left == right || bytes(left) == bytes(right))
}

#[no_mangle]
pub extern "C" fn zolt_string_compare(left: Str, right: Str) -> i64 {
    match bytes(left).cmp(bytes(right)) {
        Ordering::Less => -1,
        Ordering::Equal => 0,
        Ordering::Greater => 1,
    }
}
