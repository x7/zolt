//! Hash maps that remember the order keys were added in.

use crate::heap::allocate;
use crate::values::{equal, hash, Array, Type};
use std::ptr;

const EMPTY: u32 = u32::MAX;
const ENTRY_WORDS: usize = 3;

#[repr(C)]
pub struct Map {
    pub length: i64,
    /// Entries in insertion order. Each is: hash, key, value. A hash of zero
    /// marks an entry that was removed.
    entries: *mut u64,
    /// How many entries were ever added, which numbers the next one.
    added: u64,
    /// The number of each entry. Loops use it to find their place again after
    /// entries moved. Null while every number is the same as the position.
    order: *mut u64,
    used: usize,
    capacity: usize,
    /// Open-addressed table of positions in `entries`.
    index: *mut u32,
    index_mask: usize,
    key_type: &'static Type,
}

#[no_mangle]
pub extern "C" fn zolt_map_new(key_type: &'static Type) -> *mut Map {
    let map = allocate(std::mem::size_of::<Map>(), true) as *mut Map;
    unsafe {
        *map = Map {
            length: 0,
            entries: ptr::null_mut(),
            added: 0,
            order: ptr::null_mut(),
            used: 0,
            capacity: 0,
            index: ptr::null_mut(),
            index_mask: 0,
            key_type,
        };
    }
    map
}

impl Map {
    fn entry(&self, position: usize) -> *mut u64 {
        unsafe { self.entries.add(position * ENTRY_WORDS) }
    }

    fn order_of(&self, position: usize) -> u64 {
        if self.order.is_null() {
            return position as u64;
        }
        unsafe { *self.order.add(position) }
    }

    pub fn iter(&self) -> impl Iterator<Item = (u64, u64)> + '_ {
        (0..self.used).filter_map(|position| unsafe {
            let entry = self.entry(position);
            (*entry != 0).then(|| (*entry.add(1), *entry.add(2)))
        })
    }

    fn hash_key(&self, key: u64) -> u64 {
        hash(key, self.key_type).max(1)
    }

    fn find_position(&self, key: u64, key_hash: u64) -> Option<usize> {
        if self.capacity == 0 {
            return None;
        }
        let mut slot = key_hash as usize & self.index_mask;
        unsafe {
            loop {
                let position = *self.index.add(slot);
                if position == EMPTY {
                    return None;
                }
                let entry = self.entry(position as usize);
                if *entry == key_hash && equal(*entry.add(1), key, self.key_type) {
                    return Some(position as usize);
                }
                slot = (slot + 1) & self.index_mask;
            }
        }
    }

    pub fn find(&self, key: u64) -> Option<u64> {
        let position = self.find_position(key, self.hash_key(key))?;
        Some(unsafe { *self.entry(position).add(2) })
    }

    fn link(&mut self, position: usize, key_hash: u64) {
        let mut slot = key_hash as usize & self.index_mask;
        unsafe {
            while *self.index.add(slot) != EMPTY {
                slot = (slot + 1) & self.index_mask;
            }
            *self.index.add(slot) = position as u32;
        }
    }

    /// Makes room for more entries and drops the removed ones.
    fn grow(&mut self) {
        let capacity = (self.length as usize * 2).max(8);
        let index_size = (capacity * 2).next_power_of_two();
        let entries = allocate(capacity * ENTRY_WORDS * 8, true);
        let index = allocate(index_size * 4, false) as *mut u32;
        unsafe { ptr::write_bytes(index, 0xFF, index_size) };
        let order = if self.order.is_null() && self.length as usize == self.used {
            ptr::null_mut()
        } else {
            allocate(capacity * 8, false)
        };

        let (old_entries, old_used) = (self.entries, self.used);
        self.entries = entries;
        self.index = index;
        self.index_mask = index_size - 1;
        self.capacity = capacity;
        self.used = 0;
        for position in 0..old_used {
            unsafe {
                let old = old_entries.add(position * ENTRY_WORDS);
                if *old != 0 {
                    if !order.is_null() {
                        *order.add(self.used) = self.order_of(position);
                    }
                    ptr::copy_nonoverlapping(old, self.entry(self.used), ENTRY_WORDS);
                    self.link(self.used, *old);
                    self.used += 1;
                }
            }
        }
        self.order = order;
    }
}

#[no_mangle]
pub extern "C" fn zolt_map_set(map: &mut Map, key: u64, value: u64) {
    let key_hash = map.hash_key(key);
    if let Some(position) = map.find_position(key, key_hash) {
        unsafe { *map.entry(position).add(2) = value };
        return;
    }
    if map.used == map.capacity {
        map.grow();
    }
    let position = map.used;
    unsafe {
        let entry = map.entry(position);
        *entry = key_hash;
        *entry.add(1) = key;
        *entry.add(2) = value;
        if !map.order.is_null() {
            *map.order.add(position) = map.added;
        }
    }
    map.link(position, key_hash);
    map.added += 1;
    map.used += 1;
    map.length += 1;
}

/// Position of a key, or -1.
#[no_mangle]
pub extern "C" fn zolt_map_find(map: &Map, key: u64) -> i64 {
    map.find_position(key, map.hash_key(key))
        .map_or(-1, |position| position as i64)
}

/// The position of the next entry for a loop, or -1. The loop wants the first
/// one numbered `order` or higher. That one is at `position` or later, unless
/// removed entries were dropped since and the others moved closer to the start.
#[no_mangle]
pub extern "C" fn zolt_map_next(map: &Map, position: i64, order: i64) -> i64 {
    let mut position = (position as usize).min(map.used);
    while position > 0 && map.order_of(position - 1) >= order as u64 {
        position -= 1;
    }
    while position < map.used {
        if unsafe { *map.entry(position) } != 0 {
            return position as i64;
        }
        position += 1;
    }
    -1
}

/// The number of the entry at a position, which stays the same when it moves.
#[no_mangle]
pub extern "C" fn zolt_map_order_at(map: &Map, position: i64) -> i64 {
    map.order_of(position as usize) as i64
}

#[no_mangle]
pub extern "C" fn zolt_map_key_at(map: &Map, position: i64) -> u64 {
    unsafe { *map.entry(position as usize).add(1) }
}

#[no_mangle]
pub extern "C" fn zolt_map_value_at(map: &Map, position: i64) -> u64 {
    unsafe { *map.entry(position as usize).add(2) }
}

#[no_mangle]
pub extern "C" fn zolt_map_remove(map: &mut Map, key: u64) -> i64 {
    let Some(position) = map.find_position(key, map.hash_key(key)) else {
        return 0;
    };
    unsafe { ptr::write_bytes(map.entry(position), 0, ENTRY_WORDS) };
    map.length -= 1;
    1
}

#[no_mangle]
pub extern "C" fn zolt_map_len(map: &Map) -> i64 {
    map.length
}

#[no_mangle]
pub extern "C" fn zolt_map_clear(map: &mut Map) {
    map.length = 0;
    map.added = 0;
    map.order = ptr::null_mut();
    map.used = 0;
    map.capacity = 0;
    map.entries = ptr::null_mut();
    map.index = ptr::null_mut();
}

/// Appends every key to an empty array.
#[no_mangle]
pub extern "C" fn zolt_map_keys(map: &Map, target: &mut Array) {
    for (key, _) in map.iter() {
        crate::arrays::zolt_array_push(target, key);
    }
}

#[no_mangle]
pub extern "C" fn zolt_map_values(map: &Map, target: &mut Array) {
    for (_, value) in map.iter() {
        crate::arrays::zolt_array_push(target, value);
    }
}
