//! The garbage collected heap.
//!
//! A large range of address space is reserved up front and handed out in 64 KB
//! blocks. Small objects share a block with others of the same size; bigger
//! ones get a run of blocks. Collection marks everything reachable from task
//! stacks and globals, then reclaims blocks lazily as memory is needed.
//!
//! Marking is conservative: any word that looks like a pointer into the heap
//! keeps that object alive. This lets compiled code keep references wherever
//! it likes, including in registers.

use crate::{platform, tasks};
use std::ptr;

const BLOCK_SIZE: usize = 64 * 1024;
const RESERVED: usize = 64 * 1024 * 1024 * 1024;
const BLOCK_COUNT: usize = RESERVED / BLOCK_SIZE;
const MARK_WORDS: usize = BLOCK_SIZE / 16 / 64;
const LARGEST_SMALL: usize = 8192;
const FIRST_COLLECTION: usize = 64 * 1024 * 1024;
/// How much memory to ask the system for at a time.
const COMMIT_BLOCKS: usize = 64;

#[rustfmt::skip]
const SIZE_CLASSES: [usize; 36] = [
    16, 32, 48, 64, 80, 96, 112, 128,
    160, 192, 224, 256, 320, 384, 448, 512,
    640, 768, 896, 1024, 1280, 1536, 1792, 2048,
    2560, 3072, 3584, 4096, 4608, 5120, 5632, 6144,
    6656, 7168, 7680, 8192,
];

#[derive(Clone, Copy, PartialEq)]
#[repr(u32)]
enum BlockKind {
    // Must stay first: untouched block records are all zero.
    Free = 0,
    Small,
    LargeStart,
    LargeRest,
}

#[repr(C)]
struct Block {
    kind: BlockKind,
    /// Object size for small blocks, distance back to the first block for the
    /// rest of a large object.
    size: u32,
    slots: u32,
    /// Number of blocks in a large object.
    run: u32,
    /// Whether objects here can contain pointers.
    scan: bool,
    needs_sweep: bool,
    marks: [u64; MARK_WORDS],
}

/// A family of blocks holding objects of one size.
struct Pool {
    free: *mut usize,
    blocks: Vec<u32>,
    /// Blocks before this index have been swept since the last collection.
    swept: usize,
}

struct Heap {
    base: usize,
    /// End of the part of the range that has ever been used.
    top: usize,
    /// End of the part of the range that is ready to be used.
    committed: usize,
    /// The most blocks to use: as much as fits in this computer's memory, or
    /// the number of megabytes in `ZOLT_MAX_MEMORY`.
    limit: usize,
    table: *mut Block,
    /// Two pools per size class: without and with pointers.
    pools: Vec<Pool>,
    class_for_size: [u8; LARGEST_SMALL / 16 + 1],
    free_blocks: usize,
    search_from: usize,
    allocated: usize,
    threshold: usize,
    mark_stack: Vec<(usize, usize)>,
    globals: (usize, usize),
    /// Collections left to force, for finding bugs. See `ZOLT_GC_STRESS`.
    stress: usize,
}

/// How many objects are handed out between forced collections.
const STRESS_OBJECTS: usize = 8;

static mut HEAP: *mut Heap = ptr::null_mut();

fn heap() -> &'static mut Heap {
    // Zolt runs all tasks on one thread, so nothing else can hold this.
    unsafe { &mut *HEAP }
}

fn reserve(size: usize) -> usize {
    match platform::reserve(size) {
        Some(address) => address,
        None => crate::fail("could not reserve memory for the heap"),
    }
}

fn block_limit() -> usize {
    let wanted = std::env::var("ZOLT_MAX_MEMORY")
        .ok()
        .and_then(|megabytes| megabytes.parse::<usize>().ok());
    let size = match wanted {
        Some(megabytes) => megabytes.saturating_mul(1024 * 1024),
        None => platform::memory_size().unwrap_or(RESERVED),
    };
    (size / BLOCK_SIZE).clamp(COMMIT_BLOCKS, BLOCK_COUNT)
}

pub fn start(globals: *const u64, global_count: usize) {
    unsafe {
        // Over-reserve so the base can be rounded up to a block boundary.
        let raw = reserve(RESERVED + BLOCK_SIZE);
        let base = (raw + BLOCK_SIZE - 1) & !(BLOCK_SIZE - 1);
        let table = reserve(BLOCK_COUNT * std::mem::size_of::<Block>()) as *mut Block;

        let mut class_for_size = [0; LARGEST_SMALL / 16 + 1];
        for (units, class) in class_for_size.iter_mut().enumerate() {
            let size = units * 16;
            *class = SIZE_CLASSES.iter().position(|&limit| size <= limit).unwrap() as u8;
        }

        let pools = (0..SIZE_CLASSES.len() * 2)
            .map(|_| Pool {
                free: ptr::null_mut(),
                blocks: Vec::new(),
                swept: 0,
            })
            .collect();

        HEAP = Box::into_raw(Box::new(Heap {
            base,
            top: base,
            committed: base,
            limit: block_limit(),
            table,
            pools,
            class_for_size,
            free_blocks: 0,
            search_from: 0,
            allocated: 0,
            threshold: FIRST_COLLECTION,
            mark_stack: Vec::new(),
            globals: (globals as usize, global_count),
            stress: std::env::var("ZOLT_GC_STRESS")
                .ok()
                .and_then(|count| count.parse().ok())
                .unwrap_or(0),
        }));
    }
}

/// Allocates zeroed memory. `scan` says whether it may hold pointers.
pub fn allocate(size: usize, scan: bool) -> *mut u64 {
    let heap = heap();
    if size > LARGEST_SMALL {
        return heap.allocate_large(size, scan);
    }
    let class = heap.class_for_size[size.div_ceil(16)] as usize;
    let index = class * 2 + usize::from(scan);
    if heap.pools[index].free.is_null() {
        heap.refill(index);
    }
    let pool = &mut heap.pools[index];
    let object = pool.free;
    unsafe {
        pool.free = *object as *mut usize;
        ptr::write_bytes(object as *mut u8, 0, SIZE_CLASSES[class]);
    }
    object as *mut u64
}

#[no_mangle]
pub extern "C" fn zolt_alloc(size: i64, scan: i64) -> *mut u64 {
    allocate(size as usize, scan != 0)
}

impl Heap {
    fn block(&mut self, index: usize) -> &'static mut Block {
        unsafe { &mut *self.table.add(index) }
    }

    fn used_blocks(&self) -> usize {
        (self.top - self.base) / BLOCK_SIZE
    }

    fn block_address(&self, index: usize) -> usize {
        self.base + index * BLOCK_SIZE
    }

    /// Finds `count` neighbouring free blocks, or returns `None` when there is
    /// no room for them. The flag says whether they are fresh from the system
    /// and therefore already zero.
    fn take_blocks(&mut self, count: usize) -> Option<(usize, bool)> {
        if self.free_blocks >= count {
            let used = self.used_blocks();
            let mut run = 0;
            let mut index = if count == 1 { self.search_from } else { 0 };
            while index < used {
                if self.block(index).kind == BlockKind::Free {
                    run += 1;
                    if run == count {
                        self.free_blocks -= count;
                        if count == 1 {
                            self.search_from = index + 1;
                        }
                        return Some((index + 1 - count, false));
                    }
                } else {
                    run = 0;
                }
                index += 1;
            }
        }
        let first = self.used_blocks();
        if first + count > self.limit {
            return None;
        }
        self.top += count * BLOCK_SIZE;
        if self.top > self.committed && !self.commit() {
            self.top -= count * BLOCK_SIZE;
            return None;
        }
        Some((first, true))
    }

    /// Like `take_blocks`, but collects garbage when there is no room. Having
    /// enough free blocks isn't always enough: they can be too far apart.
    fn make_room(&mut self, count: usize) -> (usize, bool) {
        if let Some(found) = self.take_blocks(count) {
            return found;
        }
        self.collect();
        match self.take_blocks(count) {
            Some(found) => found,
            None => crate::fail("out of memory"),
        }
    }

    /// Whether there is no room for another block without a collection.
    fn is_full(&self) -> bool {
        self.free_blocks == 0 && self.used_blocks() >= self.limit
    }

    /// Makes the memory up to `top` usable, along with its block records.
    fn commit(&mut self) -> bool {
        let first = (self.committed - self.base) / BLOCK_SIZE;
        let last = self.used_blocks().next_multiple_of(COMMIT_BLOCKS).min(BLOCK_COUNT);
        let size = (last - first) * BLOCK_SIZE;
        let records = unsafe { self.table.add(first) } as usize;
        let records_size = (last - first) * std::mem::size_of::<Block>();
        if !platform::commit(self.committed, size) || !platform::commit(records, records_size) {
            return false;
        }
        self.committed += size;
        true
    }

    fn maybe_collect(&mut self, upcoming: usize) {
        if self.stress > 0 {
            self.stress -= 1;
            self.collect();
        } else if self.allocated + upcoming > self.threshold {
            self.collect();
        }
    }

    fn allocate_large(&mut self, size: usize, scan: bool) -> *mut u64 {
        if size > RESERVED {
            crate::fail("out of memory");
        }
        let count = size.div_ceil(BLOCK_SIZE);
        self.maybe_collect(count * BLOCK_SIZE);
        let (first, fresh) = self.make_room(count);
        self.allocated += count * BLOCK_SIZE;

        let start = self.block(first);
        start.kind = BlockKind::LargeStart;
        start.run = count as u32;
        start.slots = 1;
        start.scan = scan;
        start.marks[0] = 0;
        for offset in 1..count {
            let rest = self.block(first + offset);
            rest.kind = BlockKind::LargeRest;
            rest.size = offset as u32;
        }

        let address = self.block_address(first);
        if !fresh {
            unsafe { ptr::write_bytes(address as *mut u8, 0, count * BLOCK_SIZE) };
        }
        address as *mut u64
    }

    /// Gives a pool a non-empty free list.
    fn refill(&mut self, pool_index: usize) {
        self.maybe_collect(0);
        if self.sweep_some(pool_index) {
            return;
        }
        if self.is_full() {
            self.collect();
            if self.sweep_some(pool_index) {
                return;
            }
        }

        let (index, _) = self.make_room(1);
        let size = SIZE_CLASSES[pool_index / 2];
        let block = self.block(index);
        block.kind = BlockKind::Small;
        block.size = size as u32;
        block.slots = (BLOCK_SIZE / size) as u32;
        block.scan = pool_index % 2 == 1;
        block.marks = [0; MARK_WORDS];
        let pool = &mut self.pools[pool_index];
        pool.blocks.push(index as u32);
        pool.swept = pool.blocks.len();
        self.sweep(pool_index, index);
    }

    /// Sweeps blocks of a pool until one has room in it.
    fn sweep_some(&mut self, pool_index: usize) -> bool {
        while self.pools[pool_index].swept < self.pools[pool_index].blocks.len() {
            let pool = &mut self.pools[pool_index];
            let block_index = pool.blocks[pool.swept] as usize;
            pool.swept += 1;
            if self.block(block_index).needs_sweep && self.sweep(pool_index, block_index) {
                return true;
            }
        }
        false
    }

    /// Links the unmarked objects of a block into the pool's free list.
    fn sweep(&mut self, pool_index: usize, block_index: usize) -> bool {
        let address = self.block_address(block_index);
        let block = self.block(block_index);
        block.needs_sweep = false;

        let size = block.size as usize;
        let mut head: *mut usize = ptr::null_mut();
        let mut freed = 0;
        let mut kept = 0;
        for slot in (0..block.slots as usize).rev() {
            if block.marks[slot / 64] & (1 << (slot % 64)) == 0 {
                let object = (address + slot * size) as *mut usize;
                if self.stress > 0 {
                    // Make it obvious when something still uses this.
                    unsafe { ptr::write_bytes(object as *mut u8, 0xDD, size) };
                    kept += 1;
                    if kept > STRESS_OBJECTS {
                        continue;
                    }
                }
                unsafe { *object = head as usize };
                head = object;
                freed += size;
            }
        }
        self.pools[pool_index].free = head;
        self.allocated += freed;
        !head.is_null()
    }

    fn collect(&mut self) {
        let used = self.used_blocks();
        for index in 0..used {
            let block = self.block(index);
            if block.kind != BlockKind::Free {
                block.marks = [0; MARK_WORDS];
            }
        }

        let (globals, count) = self.globals;
        self.mark_range(globals, globals + count * 8);
        tasks::for_each_root_range(|start, end| self.mark_range(start, end));

        // Free blocks with nothing left in them; the rest are swept on demand.
        let mut live = 0;
        let mut index = 0;
        while index < used {
            let block = self.block(index);
            match block.kind {
                BlockKind::Small => {
                    let marked: u32 = block.marks.iter().map(|word| word.count_ones()).sum();
                    if marked == 0 {
                        block.kind = BlockKind::Free;
                        self.free_blocks += 1;
                    } else {
                        block.needs_sweep = true;
                        live += marked as usize * block.size as usize;
                    }
                    index += 1;
                }
                BlockKind::LargeStart => {
                    let run = block.run as usize;
                    if block.marks[0] == 0 {
                        for offset in 0..run {
                            self.block(index + offset).kind = BlockKind::Free;
                        }
                        self.free_blocks += run;
                    } else {
                        live += run * BLOCK_SIZE;
                    }
                    index += run;
                }
                _ => index += 1,
            }
        }

        let table = self.table;
        for pool in &mut self.pools {
            pool.free = ptr::null_mut();
            pool.swept = 0;
            pool.blocks
                .retain(|&index| unsafe { (*table.add(index as usize)).kind == BlockKind::Small });
        }
        self.search_from = 0;
        self.allocated = 0;
        self.threshold = live.max(FIRST_COLLECTION);
    }

    fn mark_range(&mut self, start: usize, end: usize) {
        self.scan_words(start, end);
        while let Some((start, end)) = self.mark_stack.pop() {
            self.scan_words(start, end);
        }
    }

    fn scan_words(&mut self, start: usize, end: usize) {
        let mut address = (start + 7) & !7;
        while address + 8 <= end {
            let word = unsafe { ptr::read(address as *const usize) };
            if word >= self.base && word < self.top {
                self.mark(word);
            }
            address += 8;
        }
    }

    #[inline]
    fn mark(&mut self, pointer: usize) {
        let mut index = (pointer - self.base) / BLOCK_SIZE;
        let mut block = self.block(index);
        if block.kind == BlockKind::LargeRest {
            index -= block.size as usize;
            block = self.block(index);
        }
        match block.kind {
            BlockKind::Small => {
                let address = self.block_address(index);
                let slot = (pointer - address) as u32 / block.size;
                if slot >= block.slots {
                    return;
                }
                let word = &mut block.marks[slot as usize / 64];
                let bit = 1 << (slot % 64);
                if *word & bit == 0 {
                    *word |= bit;
                    if block.scan {
                        let object = address + (slot * block.size) as usize;
                        self.mark_stack.push((object, object + block.size as usize));
                    }
                }
            }
            BlockKind::LargeStart if block.marks[0] == 0 => {
                block.marks[0] = 1;
                if block.scan {
                    let object = self.block_address(index);
                    let size = block.run as usize * BLOCK_SIZE;
                    self.mark_stack.push((object, object + size));
                }
            }
            _ => {}
        }
    }
}

#[no_mangle]
pub extern "C" fn zolt_gc_collect() {
    heap().collect();
}

/// Bytes handed to the program and not yet known to be garbage.
#[no_mangle]
pub extern "C" fn zolt_gc_heap_size() -> i64 {
    let heap = heap();
    ((heap.used_blocks() - heap.free_blocks) * BLOCK_SIZE) as i64
}
