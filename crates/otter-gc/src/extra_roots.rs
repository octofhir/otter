//! Heap-owned temporary operand sources.
//!
//! # Contents
//!
//! - [`ExtraRootSource`] — temporary root owners and weak-reference resolution.
//! - [`RootTrace`] separates read-only marking from typed relocation.
//! - [`RootSet`] — which roots a collection needs: every root, or only those
//!   that may name a young cell.
//! - The heap lends each live source for one synchronous callback.
//! - Nested callbacks release their own publications on return or unwind.
//!
//! # Invariants
//!
//! - Sources own their traced slots and cannot borrow the caller's stack.
//! - Nested scopes keep every outer publication alive in registration order.
//! - The heap owns permanent roots separately, including native frame state.
//! - A scavenge asks for [`RootSet::Young`]. A source may then skip a slot
//!   only when the slot can never hold a young cell: a scavenge neither
//!   moves nor frees old-space cells, so such a slot is never rewritten.
//! - Weak observations never enter the strong root walk. After strong and
//!   ephemeron reachability is complete, the collector resolves them before
//!   recycling from-space or sweeping old cells.
//!
//! # See also
//!
//! - [`crate::heap::GcHeap::with_shared_roots`]

#![forbid(unsafe_code)]

use crate::compressed::RawGc;
#[cfg(test)]
use crate::heap::GcHeap;
use crate::{GcEdge, RootRelocator};

/// A single strong-root pass. Marking accepts copies, never slot addresses.
/// Only a moving collector can supply the relocation capability.
pub enum RootTrace<'a> {
    /// Enumerate every strong edge without modifying the owner.
    Mark(&'a mut dyn FnMut(GcEdge)),
    /// Update roots that may still point into the nursery.
    Relocate(RootRelocator<'a>),
}

impl RootTrace<'_> {
    /// Which generations the current collector pass needs.
    pub fn root_set(&self) -> RootSet {
        match self {
            Self::Mark(_) => RootSet::All,
            Self::Relocate(_) => RootSet::Young,
        }
    }

    /// Trace a compressed handle in collector-writable storage.
    #[inline]
    pub fn handle<T: ?Sized>(&mut self, slot: &std::cell::Cell<crate::Gc<T>>) {
        let mut handle = slot.get();
        match self {
            Self::Mark(visit) => {
                if let Some(edge) = GcEdge::from_gc(handle) {
                    visit(edge);
                }
            }
            Self::Relocate(pass) => {
                let before = handle.offset();
                handle.relocate_root(pass);
                if handle.offset() != before {
                    slot.set(handle);
                }
            }
        }
    }
}

/// Which roots one collection visits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootSet {
    /// Every root: a full collection marks from them and may move any cell.
    All,
    /// A scavenge: roots that may name a young cell. Slots that only ever
    /// hold old-space cells may be skipped.
    Young,
}

/// Safe callback surface for owner-managed root slots not stored in the heap's
/// handle stack or global handle table.
pub trait ExtraRootSource: std::any::Any {
    /// Rewrite or forget non-owning observations after strong and ephemeron
    /// tracing. The resolver returns a survivor's current handle, or `None`
    /// for a dead target. It never marks or evacuates an object.
    ///
    /// The source must not allocate in the GC heap, reenter JavaScript,
    /// change registrations or retain the resolver. It may update its own
    /// scalar observations and invalidate dependent code. Repeated visits
    /// are allowed, including through composite registrations.
    fn process_weak(&self, _resolve: &mut dyn FnMut(RawGc) -> Option<RawGc>) {}

    /// Report strong edges or update their homes for the current phase.
    fn trace_extra_roots(&self, trace: &mut RootTrace<'_>);
}

#[cfg(test)]
mod tests {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::rc::Rc;

    use super::*;

    #[test]
    fn typed_source_marks_by_copy_and_relocates_its_own_handle() {
        use crate::{Gc, test_support::OpaqueLeaf};
        use std::cell::Cell;

        struct Source {
            slot: Cell<Gc<OpaqueLeaf>>,
            marks: Cell<usize>,
            moves: Cell<usize>,
        }

        impl ExtraRootSource for Source {
            fn trace_extra_roots(&self, trace: &mut RootTrace<'_>) {
                let before = self.slot.get().offset();
                trace.handle(&self.slot);
                match trace {
                    RootTrace::Mark(_) => {
                        assert_eq!(before, self.slot.get().offset());
                        self.marks.set(self.marks.get() + 1);
                    }
                    RootTrace::Relocate(_) => self.moves.set(self.moves.get() + 1),
                }
            }
        }

        let mut heap = GcHeap::new().unwrap();
        let young = heap.alloc(OpaqueLeaf { payload: 73 }).unwrap();
        let before = young.offset();
        let source = Source {
            slot: Cell::new(young),
            marks: Cell::new(0),
            moves: Cell::new(0),
        };
        GcHeap::with_owned_roots(
            &mut heap,
            |heap| heap,
            source,
            |heap, source| {
                heap.collect_minor(crate::heap::EmptyRoots).unwrap();
                assert_ne!(before, source.slot.get().offset());
                assert_eq!(source.moves.get(), 1);
                assert_eq!(source.marks.get(), 0);
                heap.start_incremental_mark_phase(&mut |_| {}).unwrap();
                heap.finish_incremental_mark_phase(&mut |_| {}).unwrap();
                heap.sweep_phase();
                assert!(source.marks.get() > 0);
                assert_eq!(
                    heap.borrow_current(source.slot.get())
                        .read(|body| body.payload),
                    73
                );
            },
        );
    }

    struct EmptySource;

    impl ExtraRootSource for EmptySource {
        fn trace_extra_roots(&self, _visitor: &mut RootTrace<'_>) {}
    }

    #[test]
    fn weak_owner_resolves_survivors_before_recycling_and_drops_dead_targets() {
        use crate::test_support::OpaqueLeaf;
        use std::cell::Cell;

        struct Observations {
            live: Cell<RawGc>,
            dead: Cell<RawGc>,
        }
        impl ExtraRootSource for Observations {
            fn trace_extra_roots(&self, _: &mut RootTrace<'_>) {}
            fn process_weak(&self, resolve: &mut dyn FnMut(RawGc) -> Option<RawGc>) {
                for slot in [&self.live, &self.dead] {
                    slot.set(resolve(slot.get()).unwrap_or(RawGc::NULL));
                }
            }
        }
        struct Composite(Rc<Observations>);
        impl ExtraRootSource for Composite {
            fn trace_extra_roots(&self, _: &mut RootTrace<'_>) {}
            fn process_weak(&self, resolve: &mut dyn FnMut(RawGc) -> Option<RawGc>) {
                self.0.process_weak(resolve);
            }
        }

        let mut heap = GcHeap::new().expect("heap");
        let mut live = heap.alloc(OpaqueLeaf { payload: 11 }).expect("live");
        let original = live;
        let observations = Rc::new(Observations {
            live: Cell::new(live.raw()),
            dead: Cell::new(heap.alloc(OpaqueLeaf { payload: 22 }).expect("dead").raw()),
        });
        let composite = Rc::new(Composite(observations.clone()));
        GcHeap::with_shared_roots(
            &mut heap,
            |h| h,
            composite.clone(),
            |heap, _| {
                GcHeap::with_shared_roots(
                    heap,
                    |h| h,
                    composite.clone(),
                    |heap, _| {
                        for _ in 0..2 {
                            heap.collect_minor_with_roots(&mut |visitor| visitor.handle(&mut live))
                                .expect("scavenge");
                            assert_eq!(observations.live.get(), live.raw());
                            assert_eq!(observations.dead.get(), RawGc::NULL);
                        }
                        assert_ne!(live, original);
                        heap.collect_full(&mut |visitor| visitor.handle(&mut live))
                            .expect("live full collection");
                        assert_eq!(observations.live.get(), live.raw());
                        heap.start_incremental_mark_phase(&mut |_| {})
                            .expect("split mark");
                        heap.finish_incremental_mark_phase(&mut |_| {})
                            .expect("finish split mark");
                        heap.sweep_phase();
                        assert_eq!(observations.live.get(), RawGc::NULL);
                    },
                );
            },
        );
        assert!(!heap.has_extra_roots());
    }

    #[test]
    fn guard_unregisters_source_on_unwind() {
        let mut heap = GcHeap::new().expect("heap");
        let source = Rc::new(EmptySource);
        let result = catch_unwind(AssertUnwindSafe(|| {
            GcHeap::with_shared_roots(
                &mut heap,
                |h| h,
                source,
                |heap, _| {
                    assert!(heap.has_extra_roots());
                    panic!("exercise unwind cleanup");
                },
            );
        }));
        assert!(result.is_err());
        assert!(!heap.has_extra_roots());
    }

    #[test]
    fn exact_source_query_distinguishes_unrelated_providers() {
        struct OtherSource(u8);

        impl ExtraRootSource for OtherSource {
            fn trace_extra_roots(&self, _visitor: &mut RootTrace<'_>) {
                let _ = self.0;
            }
        }

        let mut heap = GcHeap::new().expect("heap");
        let registered = Rc::new(OtherSource(1));
        let unrelated = Rc::new(OtherSource(2));

        assert!(!heap.has_extra_root_source(&*registered));
        assert!(!heap.has_extra_root_source(&*unrelated));
        let moved = GcHeap::with_shared_roots(
            &mut heap,
            |h| h,
            registered.clone(),
            |heap, _| {
                assert!(heap.has_extra_root_source(&*registered));
                assert!(!heap.has_extra_root_source(&*unrelated));
                GcHeap::with_shared_roots(
                    heap,
                    |h| h,
                    unrelated.clone(),
                    |heap, _| {
                        let moved = std::mem::replace(heap, GcHeap::new().unwrap());
                        assert!(moved.has_extra_root_source(&*unrelated));
                        assert!(!heap.has_extra_roots());
                        moved
                    },
                )
            },
        );
        assert!(!moved.has_extra_roots());
    }
}
