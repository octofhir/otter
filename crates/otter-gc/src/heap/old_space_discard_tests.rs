//! Actual old survivors, reclaimed holes and repeated full-sweep reuse.
//!
//! # Contents
//! - Large dead bodies separated by a rooted graph in one ordinary old page.
//! - Large fixed bodies retain their original address until destruction.
//! - Throughput preserves inline tail markers. ReleaseMemory discards whole pages.
//! - Capture enabled/disabled has the same drop, walk, reuse and live-value result.
//!
//! # Invariants
//! - The fixture uses real old allocations and ordinary full collection.
//! - All retained bodies are owned by typed locals.
//! - No synthetic free range, page accounting, policy or cache is installed.
//!
//! # See also
//! - [`crate::space::OldSpace`] reuses the sweep's existing recovered ranges.
//! - [`crate::compressed::discard`] verifies actual OS access and rounding.

use super::*;
use crate::FullGcGoal;
use crate::compressed::cage_base;
use crate::header::{FREE_TAG, HEADER_SIZE};
use crate::observation::{GcPauseKind, GcPauseTrigger};
use crate::page::PAGE_SIZE;
use crate::page::{CELL_SIZE, PAGE_HEADER_SIZE, align_up};
use crate::test_support::{OpaqueLeaf, OpaquePair};
use crate::trace::{BodyTracer, SafeTraceable};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

const MARKER: u64 = 0x7149_8326_5a5a_a5a5;
const DEAD_BYTES: usize = 64 * 1024;

#[repr(C)]
struct DeadCell {
    words: [u64; 2],
    dropped: Arc<AtomicUsize>,
}

impl SafeTraceable for DeadCell {
    const TYPE_TAG: u8 = 0xe8;
    fn trace_slots_safe(&mut self, _: &mut BodyTracer<'_>) {}
}

impl Drop for DeadCell {
    fn drop(&mut self) {
        assert_eq!(self.words[0], MARKER);
        assert_eq!(
            self.words[self.words.len() - 1],
            MARKER,
            "the payload reader must finish before any physical discard"
        );
        self.dropped.fetch_add(1, Ordering::Relaxed);
    }
}

// Check listing at the first payload word of a plain leaf and discard
// in the initialized tail of its dead neighbour. The destructor owns the
// fixed body until it returns. Its former bytes may then be uninitialized.
fn dead(heap: &mut GcHeap, dropped: &Arc<AtomicUsize>) -> u32 {
    struct Markers;
    impl Initialize<DeadCell> for Markers {
        type Slot = u8;
        fn run(self, _: &mut DeadCell, _: InitRead<'_>, tail: &mut [u8]) {
            tail.as_chunks_mut::<8>().0.fill(MARKER.to_ne_bytes());
        }
    }

    let first = heap
        .alloc_old(OpaqueLeaf { payload: MARKER })
        .unwrap()
        .offset();
    let head = HEADER_SIZE + size_of::<OpaqueLeaf>();
    let extra = DEAD_BYTES - head - HEADER_SIZE - size_of::<DeadCell>();
    let body = heap
        .alloc_old_with_roots_inner(
            DeadCell {
                dropped: dropped.clone(),
                words: [MARKER; 2],
            },
            true,
            extra,
            &mut |_| {},
            Markers,
        )
        .unwrap();
    assert_eq!(body.offset(), first + head as u32);
    first
}

fn walked(heap: &GcHeap) -> Vec<(u32, u8, usize)> {
    let published = heap.image_pages().next().expect("retained old page");
    let page = published.page();
    let mut entries = Vec::new();
    let mut end = PAGE_HEADER_SIZE;
    for cell in published.cells() {
        let offset = cell.offset();
        assert_eq!(offset, end);
        let bytes = cell.header().size_bytes() as usize;
        assert_ne!(bytes, 0);
        entries.push((
            page.cage_offset() + offset as u32,
            cell.header().type_tag(),
            bytes,
        ));
        end += align_up(bytes, CELL_SIZE);
    }
    assert_eq!(
        end,
        page.header().bump_cursor(),
        "the entire bump interval stays walkable"
    );
    entries
}

#[test]
fn old_space_discard_preserves_hooks_headers_repeated_sweeps_and_exact_reuse() {
    for capturing in [false, true] {
        let mut heap = GcHeap::new().unwrap();
        heap.set_gc_stress(0, false);
        if capturing {
            heap.start_gc_pause_capture(8).unwrap();
        }
        let dropped = Arc::new(AtomicUsize::new(0));
        let root = heap
            .alloc_old(OpaquePair {
                first: crate::Gc::null(),
                second: crate::Gc::null(),
            })
            .unwrap();
        let scope = crate::HandleScope::new(heap.handle_stack());
        let _first = scope.local(root);
        let a = dead(&mut heap, &dropped);
        let middle = heap.alloc_old(OpaqueLeaf { payload: 317 }).unwrap();
        heap.store_field(root, middle.erase(), |body| &mut body.first);
        let b = dead(&mut heap, &dropped);
        let last = heap.alloc_old(OpaqueLeaf { payload: 719 }).unwrap();
        heap.store_field(root, last.erase(), |body| &mut body.second);
        let _tail = dead(&mut heap, &dropped);
        heap.retire_machine_labs();
        assert_eq!(heap.old_space.page_count(), 1);
        let page_offset = heap.old_space.pages()[0].cage_offset();
        // SAFETY: the last page byte is beyond every allocated cell. The page is
        // retained by the rooted graph and remains owned through both collections.
        let tail_canary = unsafe { heap.old_space.pages()[0].base_ptr().add(PAGE_SIZE - 1) };
        unsafe { tail_canary.write(0xa5) };

        for (cycle, goal) in [FullGcGoal::Throughput, FullGcGoal::ReleaseMemory]
            .into_iter()
            .enumerate()
        {
            let trigger = if goal == FullGcGoal::Throughput {
                GcPauseTrigger::GrowthBudget
            } else {
                GcPauseTrigger::Explicit
            };
            heap.collect_full_observed(&mut |_| {}, trigger, goal)
                .unwrap();
            assert_eq!(
                dropped.load(Ordering::Relaxed),
                3,
                "every dead body drops once"
            );
            assert_eq!(heap.old_space.page_count(), 1);
            let page = &heap.old_space.pages()[0];
            assert_eq!(page.cage_offset(), page_offset);
            let entries = walked(&heap);
            let fillers: Vec<_> = entries.iter().filter(|entry| entry.1 == FREE_TAG).collect();
            assert_eq!(fillers.len(), 2);
            assert_eq!((fillers[0].0, fillers[0].2), (a, DEAD_BYTES));
            assert_eq!((fillers[1].0, fillers[1].2), (b, DEAD_BYTES));
            if goal == FullGcGoal::Throughput {
                for offset in [a, b] {
                    // SAFETY: the retained filler still covers this initialized
                    // word. No physical discard occurs in the throughput pass.
                    let first = unsafe {
                        cage_base()
                            .add(offset as usize + HEADER_SIZE)
                            .cast::<u64>()
                            .read()
                    };
                    assert_eq!(first, MARKER, "listing must not write into dead payload");
                }
            }
            if let Some(granule) = crate::compressed::discard::system_page_size() {
                let start = align_up(a as usize + HEADER_SIZE, granule);
                let end = (a as usize + DEAD_BYTES) & !(granule - 1);
                if start < end {
                    // SAFETY: these OS pages lie strictly inside the dead run.
                    unsafe {
                        if goal == FullGcGoal::ReleaseMemory {
                            assert_eq!(*cage_base().add(start), 0);
                            assert_eq!(*cage_base().add(end - 1), 0);
                        } else {
                            assert_eq!(cage_base().add(start).cast::<u64>().read(), MARKER);
                            assert_eq!(
                                cage_base().add(end - size_of::<u64>()).cast::<u64>().read(),
                                MARKER
                            );
                        }
                    }
                }
                // SAFETY: the same unused bump-tail address stays mapped.
                assert_eq!(
                    unsafe { tail_canary.read() },
                    if goal == FullGcGoal::ReleaseMemory {
                        0
                    } else {
                        0xa5
                    }
                );
            } else {
                assert_eq!(unsafe { tail_canary.read() }, 0xa5);
            }
            assert_eq!(heap.gc_stats().gc_cycles, cycle as u64 + 1);
            heap.borrow_current(middle)
                .read(|body| assert_eq!(body.payload, 317));
            heap.borrow_current(last)
                .read(|body| assert_eq!(body.payload, 719));
        }

        let extra = DEAD_BYTES - HEADER_SIZE - size_of::<OpaqueLeaf>();
        let reused_b = heap
            .alloc_old_trailing_with_roots(OpaqueLeaf { payload: 1103 }, extra, &mut |_| {})
            .unwrap();
        let reused_a = heap
            .alloc_old_trailing_with_roots(OpaqueLeaf { payload: 1459 }, extra, &mut |_| {})
            .unwrap();
        assert_eq!(reused_b.offset(), b);
        assert_eq!(reused_a.offset(), a);
        assert_eq!(
            heap.old_space.page_count(),
            1,
            "reuse cannot consume another page"
        );
        let second_root = heap
            .alloc_old(OpaquePair {
                first: reused_b.erase(),
                second: reused_a.erase(),
            })
            .unwrap();
        let _second = scope.local(second_root);
        heap.collect_full(&mut |_| {}).unwrap();
        assert_eq!(dropped.load(Ordering::Relaxed), 3);
        assert_eq!(heap.old_space.page_count(), 1);
        walked(&heap);
        for (leaf, expected) in [
            (middle, 317),
            (last, 719),
            (reused_b, 1103),
            (reused_a, 1459),
        ] {
            heap.borrow_current(leaf)
                .read(|body| assert_eq!(body.payload, expected));
        }
        if capturing {
            let capture = heap.take_gc_pause_capture().unwrap();
            assert!(!capture.incomplete);
            assert_eq!(capture.dropped_records, 0);
            let full: Vec<_> = capture
                .records
                .iter()
                .filter(|record| record.kind == GcPauseKind::Full)
                .collect();
            assert_eq!(full.len(), 3);
            assert_eq!(full[0].trigger, GcPauseTrigger::GrowthBudget);
            assert_eq!(full[1].trigger, GcPauseTrigger::Explicit);
            assert_eq!(full[2].trigger, GcPauseTrigger::Explicit);
            for (index, record) in full.iter().enumerate() {
                assert_eq!(
                    record.outcome,
                    crate::observation::GcPauseOutcome::Completed
                );
                assert_eq!(record.full_cycles_after, index as u64 + 1);
            }
        }
    }
}

#[test]
fn wide_fixed_body_drops_in_its_original_cell_once() {
    struct Wide {
        words: [u64; 8190],
        address: Arc<AtomicUsize>,
    }
    impl SafeTraceable for Wide {
        const TYPE_TAG: u8 = 0xe8;
        fn trace_slots_safe(&mut self, _: &mut BodyTracer<'_>) {}
    }
    impl Drop for Wide {
        fn drop(&mut self) {
            assert_eq!(self.words[0], MARKER);
            assert_eq!(self.words[8189], MARKER);
            assert_eq!(
                self.address.swap(0, Ordering::Relaxed),
                std::ptr::from_ref(self).addr()
            );
        }
    }
    let mut heap = GcHeap::new().unwrap();
    heap.set_gc_stress(0, false);
    let address = Arc::new(AtomicUsize::new(0));
    let wide = heap
        .alloc_old(Wide {
            words: [MARKER; 8190],
            address: address.clone(),
        })
        .unwrap();
    heap.borrow_current(wide)
        .read(|body| address.store(std::ptr::from_ref(body).addr(), Ordering::Relaxed));
    heap.collect_full(&mut |_| {}).unwrap();
    heap.finish_sweeping();
    assert_eq!(address.load(Ordering::Relaxed), 0);
    assert_eq!(Arc::strong_count(&address), 1);
}
