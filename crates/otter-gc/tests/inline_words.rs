//! Bounded initialization of inline integer tails.
//!
//! # Contents
//! - Rejected sizes, short sources and successful reuse in both generations.
//!
//! # Invariants
//! A failed allocation releases its fixed body once. The iterator only
//! supplies logical words, even when a further word fits in the padding.
//!
//! # See also
//! [GcHeap::alloc_inline_words] owns admission and publication.

#![forbid(unsafe_code)]

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicUsize, Ordering};

use otter_gc::{BodyTracer, EmptyRoots, GcHeap, OutOfMemory, SafeTraceable, SitePlacement};

struct Body(&'static AtomicUsize);

impl Drop for Body {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

impl SafeTraceable for Body {
    const TYPE_TAG: u8 = 0x67;
    const INLINE_RECORD: bool = true;
    fn trace_slots_safe(&mut self, _: &mut BodyTracer<'_>) {}
}

#[test]
fn inline_words_stop_at_the_requested_length_and_rollback_on_short_input() {
    static DROPS: AtomicUsize = AtomicUsize::new(0);
    let mut heap = GcHeap::new().unwrap();
    heap.register_traceable::<Body>();
    heap.set_gc_stress(0, false);
    for placement in [SitePlacement::Young(0), SitePlacement::Old] {
        let before = DROPS.load(Ordering::Relaxed);
        let mut source = [0x1234_u16].into_iter();
        let refused = heap.alloc_inline_words(
            Body(&DROPS),
            usize::MAX,
            placement,
            &mut |_| {},
            &mut source,
        );
        assert!(matches!(
            refused,
            Err(OutOfMemory::AllocationTooLarge { .. })
        ));
        assert_eq!(source.len(), 1);
        assert_eq!(DROPS.load(Ordering::Relaxed), before + 1);

        let aborted = catch_unwind(AssertUnwindSafe(|| {
            heap.alloc_inline_words(Body(&DROPS), 3, placement, &mut |_| {}, &mut source)
        }));
        assert!(aborted.is_err());
        assert_eq!(source.len(), 0);
        assert_eq!(DROPS.load(Ordering::Relaxed), before + 2);

        // An odd word count leaves room for another u16 in the aligned cell.
        let mut words = [1_u16, 2, 3, 4].into_iter();
        heap.alloc_inline_words(Body(&DROPS), 3, placement, &mut |_| {}, &mut words)
            .unwrap();
        assert_eq!(words.as_slice(), &[4]);
        let mut empty = [42_u8].into_iter();
        heap.alloc_inline_words(Body(&DROPS), 0, placement, &mut |_| {}, &mut empty)
            .unwrap();
        assert_eq!(empty.as_slice(), &[42]);
        assert_eq!(DROPS.load(Ordering::Relaxed), before + 2);

        heap.collect_minor(EmptyRoots).unwrap();
        heap.collect_full(&mut |_| {}).unwrap();
        // Join any background sweep before inspecting the final drop count.
        assert_eq!(heap.gc_stats().live_objects, 0);
        assert_eq!(DROPS.load(Ordering::Relaxed), before + 4);
    }
    drop(heap);
    assert_eq!(DROPS.load(Ordering::Relaxed), 8);
}

#[test]
fn inline_words_rollback_and_reuse_after_a_partial_large_bank() {
    static DROPS: AtomicUsize = AtomicUsize::new(0);
    let mut heap = GcHeap::new().unwrap();
    heap.register_traceable::<Body>();
    heap.set_gc_stress(0, false);
    let mut expected = 0;
    for placement in [SitePlacement::Young(0), SitePlacement::Old] {
        for count in [1, 3, 32, 129, 32765, 131073] {
            let aborted = catch_unwind(AssertUnwindSafe(|| {
                heap.alloc_inline_units(
                    Body(&DROPS),
                    count,
                    placement,
                    &mut |_| {},
                    |slots: &mut [u16], _| {
                        assert_eq!(slots.len(), count);
                        slots.fill(0xdead);
                        panic!("abort before publication");
                    },
                )
            }));
            assert!(aborted.is_err());
            expected += 1;
            assert_eq!(DROPS.load(Ordering::Relaxed), expected);
            heap.alloc_inline_units(
                Body(&DROPS),
                count,
                placement,
                &mut |_| {},
                |slots: &mut [u16], _| {
                    assert_eq!(slots.len(), count);
                    assert!(slots.iter().all(|&slot| slot == 0));
                    slots[count - 1] = 0xbeef;
                },
            )
            .unwrap();
            heap.collect_minor(EmptyRoots).unwrap();
            heap.collect_full(&mut |_| {}).unwrap();
            assert_eq!(heap.gc_stats().live_objects, 0);
            expected += 1;
            assert_eq!(DROPS.load(Ordering::Relaxed), expected);
        }
    }
}
