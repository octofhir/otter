//! Pointer-compression invariants: `Gc<T>` is a `u32`,
//! decompresses identically every time, and stays inside the
//! cage for every allocation produced by the heap.
//!
//! See task 72 — gates: every allocation lands inside the cage
//! and the offset round-trips identity.

#![forbid(unsafe_code)]

use std::mem::size_of;

use otter_gc::compressed::cage_base_addr;
use otter_gc::raw::{LocalTransfer as _, RawGc};
use otter_gc::trace::{BodyTracer, SafeTraceable};
use otter_gc::{GcHeap, cage_size};

struct Bytes32 {
    data: [u8; 32],
}

impl SafeTraceable for Bytes32 {
    const TYPE_TAG: u8 = 0x10;
    fn trace_slots_safe(&mut self, _: &mut BodyTracer<'_>) {}
}

#[test]
fn gc_is_u32_sized() {
    assert_eq!(size_of::<otter_gc::Gc<Bytes32>>(), 4);
    assert_eq!(size_of::<RawGc>(), 4);
}

#[test]
fn alloc_offsets_round_trip_inside_cage() {
    let mut heap = GcHeap::new().expect("heap");
    let scope = otter_gc::HandleScope::new(heap.handle_stack());
    let mut offsets = Vec::new();
    for i in 0..256 {
        let root = scope
            .alloc(
                &mut heap,
                Bytes32 {
                    data: [i as u8; 32],
                },
            )
            .expect("alloc");
        let g = root.for_store(&heap);
        let off = g.offset();
        assert_eq!(root.read(&heap, |bytes| bytes.data[0]), i as u8);
        let cage_lo = cage_base_addr();
        let cage_hi = cage_lo + cage_size();
        let addr = g.as_header_ptr() as usize;
        assert!(
            addr >= cage_lo && addr < cage_hi,
            "Gc<T> outside cage: addr=0x{:x} cage=[0x{:x}, 0x{:x})",
            addr,
            cage_lo,
            cage_hi
        );
        // Decompression identity.
        assert_eq!(addr - cage_lo, off as usize);
        offsets.push(off);
    }
    // Every offset is unique (no aliasing).
    let mut sorted = offsets.clone();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(sorted.len(), offsets.len(), "duplicate offsets observed");
}
