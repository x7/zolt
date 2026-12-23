//! Operations on arrays that need to manage memory.

use crate::heap::allocate;
use crate::values::{bytes, Array, Str};
use std::ptr;

#[no_mangle]
pub extern "C" fn zolt_array_new(capacity: i64, scan: i64) -> *mut Array {
    let data = if capacity > 0 {
        allocate(capacity as usize * 8, scan != 0)
    } else {
        ptr::null_mut()
    };
    let array = allocate(std::mem::size_of::<Array>(), true) as *mut Array;
    unsafe {
        *array = Array {
            length: 0,
            capacity,
            data,
            scan,
        };
    }
    array
}

fn reserve(array: &mut Array, needed: i64) {
    if needed <= array.capacity {
        return;
    }
    let capacity = needed.max(array.capacity * 2).max(4);
    let data = allocate(capacity as usize * 8, array.scan != 0);
    if array.length > 0 {
        unsafe { ptr::copy_nonoverlapping(array.data, data, array.length as usize) };
    }
    array.data = data;
    array.capacity = capacity;
}

#[no_mangle]
pub extern "C" fn zolt_array_push(array: &mut Array, value: u64) {
    if array.length == array.capacity {
        reserve(array, array.length + 1);
    }
    unsafe { *array.data.add(array.length as usize) = value };
    array.length += 1;
}

/// Removes the last item. The caller checks that there is one.
#[no_mangle]
pub extern "C" fn zolt_array_take_last(array: &mut Array) -> u64 {
    array.length -= 1;
    unsafe { ptr::replace(array.data.add(array.length as usize), 0) }
}

#[no_mangle]
pub extern "C" fn zolt_array_insert(array: &mut Array, index: i64, value: u64) {
    if index < 0 || index > array.length {
        crate::fail(&format!(
            "can't insert at index {index} in an array of length {}",
            array.length
        ));
    }
    reserve(array, array.length + 1);
    unsafe {
        let target = array.data.add(index as usize);
        ptr::copy(target, target.add(1), (array.length - index) as usize);
        *target = value;
    }
    array.length += 1;
}

#[no_mangle]
pub extern "C" fn zolt_array_remove(array: &mut Array, index: i64) -> u64 {
    if index < 0 || index >= array.length {
        crate::fail(&format!(
            "can't remove index {index} from an array of length {}",
            array.length
        ));
    }
    unsafe {
        let target = array.data.add(index as usize);
        let value = *target;
        ptr::copy(target.add(1), target, (array.length - index - 1) as usize);
        array.length -= 1;
        *array.data.add(array.length as usize) = 0;
        value
    }
}

/// Copies part of an array. Bounds are clamped, like in JavaScript.
#[no_mangle]
pub extern "C" fn zolt_array_slice(array: &Array, start: i64, end: i64) -> *mut Array {
    let end = end.clamp(0, array.length);
    let start = start.clamp(0, end);
    let copy = zolt_array_new(end - start, array.scan);
    unsafe {
        if end > start {
            let source = array.data.add(start as usize);
            ptr::copy_nonoverlapping(source, (*copy).data, (end - start) as usize);
        }
        (*copy).length = end - start;
    }
    copy
}

#[no_mangle]
pub extern "C" fn zolt_array_extend(array: &mut Array, other: &Array) {
    let added = other.length;
    reserve(array, array.length + added);
    if added > 0 {
        unsafe {
            let target = array.data.add(array.length as usize);
            ptr::copy_nonoverlapping(other.data, target, added as usize);
        }
    }
    array.length += added;
}

#[no_mangle]
pub extern "C" fn zolt_array_reverse(array: &mut Array) {
    array.items_mut().reverse();
}

#[no_mangle]
pub extern "C" fn zolt_array_clear(array: &mut Array) {
    array.length = 0;
    array.capacity = 0;
    array.data = ptr::null_mut();
}

#[no_mangle]
pub extern "C" fn zolt_array_sort_ints(array: &mut Array) {
    array.items_mut().sort_unstable_by_key(|&item| item as i64);
}

#[no_mangle]
pub extern "C" fn zolt_array_sort_floats(array: &mut Array) {
    array
        .items_mut()
        .sort_unstable_by(|&left, &right| f64::from_bits(left).total_cmp(&f64::from_bits(right)));
}

#[no_mangle]
pub extern "C" fn zolt_array_sort_strings(array: &mut Array) {
    array
        .items_mut()
        .sort_by(|&left, &right| bytes(left as Str).cmp(bytes(right as Str)));
}
