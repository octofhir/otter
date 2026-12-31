//! Move a claimed nursery owner into a fresh page slot.
//!
//! # Contents
//! - [MoveSource::transfer] selects the scalar width from the registered prefix.
//! - Short records move as one Rust value, including their inline array.
//! - Variable records move in fixed arrays followed by the final partial run.
//!   Both page loans are consumed before the destination header is published.
//!
//! # Invariants
//! The shared header is excluded. No worker materializes a thread-local T,
//! invokes its methods or runs its destructor. The moved-out slot remains
//! uninitialized until the page is reused. Spare suffix bits and the last
//! partial word need not be initialized. No tail slot owns Rust resources.
//!
//! # See also
//! [crate::trace::ClaimedCell] publishes forwarding after the move.

#![forbid(unsafe_code)]

use super::{Fixed, GcHeader, MaybeUninit, Prefix, SafeTraceable, Storage, TailSlot};
use crate::page::{FreshCell, fixed_bytes};
use crate::trace::cell::MoveSource;

impl MoveSource<'_> {
    pub(in crate::trace) fn transfer<T: SafeTraceable>(
        self,
        target: FreshCell<'_>,
        header: GcHeader,
    ) {
        debug_assert_eq!(self.layout.ty, std::any::TypeId::of::<T>());
        const {
            assert!(size_of::<Fixed<T>>() == fixed_bytes::<T>());
        }
        if fixed_bytes::<T>().is_multiple_of(8) {
            self.move_bank::<T, u64>(target, header);
        } else {
            self.move_bank::<T, u32>(target, header);
        }
    }

    /// Both bounds are checked before withdrawing the old owner. No
    /// method or destructor of T can run on the copying worker.
    #[inline(always)]
    fn move_record<T: SafeTraceable, W: TailSlot, const N: usize>(
        self,
        target: FreshCell<'_>,
        header: GcHeader,
    ) {
        let [dst] = target
            .into_vacancy()
            .records::<Prefix<MaybeUninit<Storage<Fixed<T>, [W; N]>>>>()
        else {
            panic!("wrong evacuation stride")
        };
        let src = self.record::<T, W, N>().project();
        dst.write(Prefix {
            header,
            fixed: std::mem::replace(src, MaybeUninit::uninit()),
        });
    }

    #[inline(always)]
    fn move_bank<T: SafeTraceable, W>(self, target: FreshCell<'_>, header: GcHeader)
    where
        MaybeUninit<W>: TailSlot,
    {
        let extra = self.aligned - size_of::<Prefix<T>>();
        if T::INLINE_RECORD {
            macro_rules! array {
                ($n:literal) => {
                    return self.move_record::<T, MaybeUninit<W>, $n>(target, header)
                };
            }
            crate::page::record_length!(extra / size_of::<W>(), array, ());
        }
        let dst = target.destination::<Fixed<T>, MaybeUninit<W>>(extra);
        let src = self.take_storage::<T, MaybeUninit<W>>(extra).project();
        move_blocks(src.tail, dst.tail);
        dst.fixed.write(Prefix {
            header,
            fixed: std::mem::replace(src.fixed, MaybeUninit::uninit()),
        });
    }
}

/// Transfer ownership without ever requiring initialized scalar padding or
/// a Copy implementation. Slice lengths are checked before taking any slot.
/// Fixed-size chunks keep stack usage independent of the allocation size.
fn move_blocks<W>(source: &mut [MaybeUninit<W>], destination: &mut [MaybeUninit<W>]) {
    const SLOTS: usize = 32;
    assert_eq!(source.len(), destination.len());
    let (pages, rest) = source.as_chunks_mut::<SLOTS>();
    let (out, last) = destination.as_chunks_mut::<SLOTS>();
    for (from, to) in pages.iter_mut().zip(out) {
        *to = std::mem::replace(from, [const { MaybeUninit::uninit() }; SLOTS]);
    }
    for (from, to) in rest.iter_mut().zip(last) {
        *to = std::mem::replace(from, MaybeUninit::uninit());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BodyTracer, EmptyRoots, GcHeap, HandleScope};
    use std::{cell::Cell, rc::Rc};

    #[repr(transparent)]
    struct Tiny(u8);

    impl SafeTraceable for Tiny {
        const TYPE_TAG: u8 = 0xd3;
        const INLINE_RECORD: bool = true;
        fn trace_slots_safe(&mut self, _: &mut BodyTracer<'_>) {}
    }

    struct LocalOwner(Rc<Cell<usize>>);

    impl Drop for LocalOwner {
        fn drop(&mut self) {
            self.0.set(self.0.get() + 1);
        }
    }

    impl SafeTraceable for LocalOwner {
        const TYPE_TAG: u8 = 0xd4;
        const INLINE_RECORD: bool = true;
        fn trace_slots_safe(&mut self, _: &mut BodyTracer<'_>) {}
    }

    #[test]
    fn odd_tail_and_local_owner_survive_both_moves() {
        let mut heap = GcHeap::new().unwrap();
        heap.set_gc_stress(0, false);
        let scope = HandleScope::new(heap.handle_stack());
        let drops = Rc::new(Cell::new(0));
        let owner = scope.alloc(&mut heap, LocalOwner(drops.clone())).unwrap();
        let tiny = scope.local(
            heap.alloc_trailing_with_roots(Tiny(17), 11, &mut |_| {})
                .unwrap(),
        );
        let data = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];
        tiny.borrow(&heap)
            .with_current_body("initialize tail", |mut body| {
                body.append_bytes::<Tiny>(0, &data);
            });
        for young in [true, false] {
            let before = tiny.load(&heap);
            heap.collect_minor(EmptyRoots).unwrap();
            assert_ne!(before, tiny.load(&heap));
            assert_eq!(tiny.borrow(&heap).is_young(), young);
            tiny.borrow(&heap)
                .with_current_body("check tail", |mut body| {
                    let (fixed, tail) = body.units::<Tiny, u8>(12, data.len());
                    assert_eq!(fixed.0, 17);
                    assert_eq!(tail, data);
                });
            owner.read(&heap, |body| assert!(Rc::ptr_eq(&body.0, &drops)));
            assert_eq!(drops.get(), 0);
            assert_eq!(Rc::strong_count(&drops), 2);
        }
        drop(scope);
        drop(heap);
        assert_eq!(drops.get(), 1);
        assert_eq!(Rc::strong_count(&drops), 1);
    }
    #[test]
    fn odd_and_wide_arrays_move_with_their_owner_and_drop_once() {
        use crate::SitePlacement;
        let drops = Rc::new(Cell::new(0));
        let mut heap = GcHeap::new().unwrap();
        heap.register_traceable::<LocalOwner>();
        heap.set_gc_stress(0, false);
        let scope = HandleScope::new(heap.handle_stack());
        let mut owners = Vec::new();
        for count in [
            0, 1, 2, 3, 4, 5, 8, 9, 18, 35, 36, 37, 127, 128, 129, 255, 256, 257, 4097, 32765,
        ] {
            let mut words = (0..=count).map(|n| n as u16);
            let edge = heap
                .alloc_inline_words(
                    LocalOwner(drops.clone()),
                    count,
                    SitePlacement::Young(0),
                    &mut |_| {},
                    &mut words,
                )
                .unwrap();
            assert_eq!(words.next(), Some(count as u16));
            owners.push((scope.local(edge), count));
        }
        for young in [true, false] {
            heap.collect_minor(EmptyRoots).unwrap();
            for &(ref owner, count) in &owners {
                assert_eq!(owner.borrow(&heap).is_young(), young);
                owner
                    .borrow(&heap)
                    .with_current_body("wide record", |mut body| {
                        let (fixed, units) = body
                            .units::<LocalOwner, u16>(crate::page::align_up(count * 2, 8), count);
                        assert!(Rc::ptr_eq(&fixed.0, &drops));
                        assert!(units.iter().copied().eq(0..count as u16));
                    });
            }
            assert_eq!(drops.get(), 0);
        }
        let count = owners.len();
        drop(owners);
        drop(scope);
        drop(heap);
        assert_eq!(drops.get(), count);
    }

    #[test]
    fn interrupted_publication_drops_only_unplaced_owners() {
        let drops = Rc::new(Cell::new(0));
        let mut heap = GcHeap::new().unwrap();
        heap.register_traceable::<LocalOwner>();
        heap.set_gc_stress(0, false);
        let stride = GcHeap::cell_bytes::<LocalOwner>(8);
        assert!(
            heap.ensure_machine_allocation_with_roots(4 * stride, &mut |_| {})
                .unwrap()
        );
        let page = [19, 2, 17, 8].map(|key| (key, LocalOwner(drops.clone()), [key as u16; 4]));
        let mut observed = Vec::new();
        {
            let mut group = heap.carve(4 * stride).unwrap();
            let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                group.place_inline_run(page.into_iter(), |key, _| {
                    observed.push(key);
                    assert_ne!(key, 2, "interrupt after publication");
                });
            }));
            assert!(failed.is_err());
            assert_eq!(observed, [19, 2]);
            assert_eq!(group.remaining(), 2 * stride);
            assert_eq!(drops.get(), 2);
        }
        drop(heap);
        assert_eq!(drops.get(), 4);
    }

    #[test]
    fn inline_words_page_reuses_unpublished_suffix_and_moves_completed_records() {
        use std::panic::{AssertUnwindSafe, catch_unwind};
        let drops = Rc::new(Cell::new(0));
        let mut heap = GcHeap::new().unwrap();
        heap.register_traceable::<LocalOwner>();
        heap.set_gc_stress(0, false);
        let stride = GcHeap::cell_bytes::<LocalOwner>(8);
        let bytes = stride * 32;
        assert!(
            heap.ensure_machine_allocation_with_roots(bytes, &mut |_| {})
                .unwrap()
        );
        let scope = HandleScope::new(heap.handle_stack());
        let mut cells = Vec::new();
        {
            let mut group = heap.carve(bytes).unwrap();
            let failed = catch_unwind(AssertUnwindSafe(|| {
                group.place_inline_run(
                    (0..32).map(|i| {
                        assert_ne!(i, 17, "interrupted producer");
                        (i, LocalOwner(drops.clone()), [i as u16; 4])
                    }),
                    |_, cell| cells.push(scope.local(cell)),
                );
            }));
            assert!(failed.is_err());
            assert_eq!(cells.len(), 17);
            assert_eq!(group.remaining(), 15 * stride);
            assert!(
                catch_unwind(AssertUnwindSafe(|| {
                    group.place_inline_run(
                        (0..16).map(|i| (i, LocalOwner(drops.clone()), [0u16; 4])),
                        |_, _| unreachable!(),
                    );
                }))
                .is_err()
            );
            assert_eq!(drops.get(), 0);
            group.place_inline_run(
                (0..15).map(|i| (i, LocalOwner(drops.clone()), [(i + 17) as u16; 4])),
                |_, cell| cells.push(scope.local(cell)),
            );
            assert_eq!(group.remaining(), 0);
        }
        for pair in cells.windows(2) {
            assert_eq!(
                pair[1].load(&heap).offset() - pair[0].load(&heap).offset(),
                stride as u32
            );
        }
        for young in [true, false] {
            heap.collect_minor(EmptyRoots).unwrap();
            for (i, cell) in cells.iter().enumerate() {
                cell.borrow(&heap)
                    .with_current_body("verify page array", |mut body| {
                        let (_, tail) = body.units::<LocalOwner, u16>(8, 4);
                        assert_eq!(tail, &[i as u16; 4]);
                    });
                assert_eq!(cell.borrow(&heap).is_young(), young);
            }
            assert_eq!(drops.get(), 0);
        }
        drop(cells);
        drop(scope);
        drop(heap);
        assert_eq!(drops.get(), 32);
    }
}
