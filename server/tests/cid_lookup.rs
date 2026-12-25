//! Looking up a connection must not allocate: it happens for every packet.

use server::cid::Cid;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

thread_local!(static ALLOCATIONS: Cell<usize> = const { Cell::new(0) });

struct Counting;

// SAFETY: defers to the system allocator; the counter does not allocate.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.with(|n| n.set(n.get() + 1));
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

#[test]
fn lookups_do_not_allocate() {
    let mut map = rustc_hash::FxHashMap::default();
    for i in 0..1000u32 {
        map.insert(Cid::new(&i.to_le_bytes()).unwrap(), i);
    }
    let before = ALLOCATIONS.with(Cell::get);
    for i in 0..1000u32 {
        assert_eq!(map.get(&Cid::new(&i.to_le_bytes()).unwrap()), Some(&i));
    }
    assert_eq!(ALLOCATIONS.with(Cell::get), before);
    // The counter does see allocations.
    drop(std::hint::black_box(vec![1u8]));
    assert_eq!(ALLOCATIONS.with(Cell::get), before + 1);
}
