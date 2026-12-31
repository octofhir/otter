//! Measure allocation-site feedback, allocation and explicit GC pauses.
//!
//! # Contents
//! - CSV samples for a hot site and a working set spanning multiple chunks.
//!
//! # Invariants
//! - Keep half of the 8192 tagged bodies rooted through the minor pause.
//! - Drop all handles before the full pause. Reject accidental collections
//!   during allocation so they cannot be attributed to a different phase.
//!
//! # See also
//! - `otter_gc::pretenuring` owns the address-stable site directory.

#![forbid(unsafe_code)]

use otter_gc::{BodyTracer, EmptyRoots, GcHeap, HandleScope, SafeTraceable, SitePlacement};
use std::time::Instant;

struct Leaf {
    _payload: [u8; 32],
}

impl SafeTraceable for Leaf {
    const TYPE_TAG: u8 = 0xf2;
    fn trace_slots_safe(&mut self, _: &mut BodyTracer<'_>) {}
}

fn main() {
    otter_gc::init_cage_with_size(512 * 1024 * 1024).expect("cage");
    println!("sites,registration_ns,feedback_ns,allocation_ns,minor_ns,full_ns");
    for sites in [1u16, 1024] {
        let mut heap = GcHeap::new().expect("heap");
        heap.register_traceable::<Leaf>();
        let start = Instant::now();
        for site in 1..=sites {
            assert_eq!(heap.allocation_sites_mut().register(), site);
        }
        let registration = start.elapsed().as_nanos();
        for round in 0..55 {
            let table = heap.allocation_sites_mut();
            let start = Instant::now();
            for i in 0..8192 {
                table.record_created(1 + (i & (sites - 1)));
            }
            let feedback = start.elapsed().as_nanos();
            table.digest(false);
            let before = heap.gc_cycle_counts();
            let scope = HandleScope::new(heap.handle_stack());
            let start = Instant::now();
            for i in 0..8192 {
                let site = 1 + (i & (sites - 1));
                let value = Leaf { _payload: [0; 32] };
                let placement = SitePlacement::Young(site);
                if i % 2 == 0 {
                    scope
                        .alloc_at_site(&mut heap, value, placement)
                        .expect("rooted allocation");
                } else {
                    heap.alloc_trailing_at_site_with_roots_initialized(
                        value,
                        0,
                        placement,
                        &mut |_| {},
                        |_, _| {},
                    )
                    .expect("young allocation");
                }
            }
            let allocation = start.elapsed().as_nanos();
            assert_eq!(before, heap.gc_cycle_counts());
            let start = Instant::now();
            heap.collect_minor(EmptyRoots).expect("minor");
            let minor = start.elapsed().as_nanos();
            drop(scope);
            let start = Instant::now();
            heap.collect_full(&mut |_| {}).expect("full");
            let full = start.elapsed().as_nanos();
            if round >= 5 {
                println!("{sites},{registration},{feedback},{allocation},{minor},{full}");
            }
        }
    }
}
