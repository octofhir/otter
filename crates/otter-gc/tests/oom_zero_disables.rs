//! Cap = 0 disables enforcement: the heap satisfies bulk
//! allocations limited only by the cage.
//!
//! Task 73 step 2.
//!
//! # See also
//!
//! - GC architecture plan §1.2 NF3.

#![forbid(unsafe_code)]

use otter_gc::trace::{BodyTracer, SafeTraceable};
use otter_gc::{GcHeap, init_cage_with_size};

/// 200 KiB trailing payload — > LARGE_OBJECT_THRESHOLD so each Big
/// occupies its own LOS page. 500 instances ≈ 100 MiB total,
/// well above the default informational cap a 0-cap test
/// represents. The payload trails the body so the allocator never moves
/// it by value.
struct Big {
    _length: u64,
}

const PAYLOAD_BYTES: usize = 200 * 1024;

impl SafeTraceable for Big {
    const TYPE_TAG: u8 = 0x32;
    fn trace_slots_safe(&mut self, _: &mut BodyTracer<'_>) {}
}

#[test]
fn cap_zero_allows_100mb_of_allocations() {
    // 256 MiB cage so the bulk allocations fit (each integration
    // test is its own binary so this init does not race other
    // tests).
    let _ = init_cage_with_size(256 * 1024 * 1024);
    let mut heap = GcHeap::with_max_heap_bytes(0).expect("heap");
    assert_eq!(heap.max_heap_bytes(), 0);
    let target_bytes: u64 = 100 * 1024 * 1024;
    let mut allocated_bytes: u64 = 0;
    while allocated_bytes < target_bytes {
        heap.alloc_trailing_with_roots(Big { _length: 0 }, PAYLOAD_BYTES, &mut |_| {})
            .expect("alloc must succeed when cap is disabled");
        allocated_bytes += 200 * 1024;
    }
    assert!(allocated_bytes >= target_bytes);
    // tracked_bytes is reserved for cap enforcement and is not
    // updated on the disabled-cap fast path; embedders observe
    // live bytes via stats() instead. Verify the regular accounting saw
    // the load: the dead `Big`s are released by the scavenges and full GCs
    // along the way, so only the cumulative allocation total covers it.
    assert!(heap.gc_stats().alloc_bytes_total >= target_bytes);
    // oom_flag is never set when the cap is disabled.
    assert!(!heap.oom_flag().load(std::sync::atomic::Ordering::Relaxed));
}
