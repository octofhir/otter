//! Type-erased runtime root source registered with a heap.
//!
//! # Contents
//!
//! - [`ExtraRootSource`] — root owners, pre-collection observation hooks, and
//!   weak-reference resolution, and the post-mark table sweep.
//! - [`RootTrace`] separates read-only marking from typed relocation.
//! - [`RootSet`] — which roots a collection needs: every root, or only those
//!   that may name a young cell.
//! - [`SourceRegistry`] lends each live source for one synchronous callback.
//! - Nested callbacks release their own publications on return or unwind.
//!
//! # Invariants
//!
//! - Shared registrations borrow their source through the callback. Active
//!   mutators stay stationary under the heap's scoped dispatch contract.
//! - A registration contains one address and one dispatch function. The
//!   callback cannot keep the source reference after a collection phase.
//! - The heap keeps registrations in publication order and traces **every** live
//!   entry, so a nested registration never hides an outer scope's roots from
//!   a collection triggered inside the inner scope.
//! - The VM crate implements only the safe trait; the raw pointer dereference is
//!   kept inside this crate's audited unsafe boundary.
//! - A scavenge asks for [`RootSet::Young`]. A source may then skip a slot
//!   only when the slot can never hold a young cell: a scavenge neither
//!   moves nor frees old-space cells, so such a slot is never rewritten.
//! - Weak observations never enter the strong root walk. After strong and
//!   ephemeron reachability is complete, the collector resolves them before
//!   recycling from-space or sweeping old cells.
//!
//! # See also
//!
//! - [`crate::heap::GcHeap::with_extra_roots`]

use crate::compressed::RawGc;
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
pub trait ExtraRootSource {
    /// Discard or summarize ephemeral observations before the collector moves
    /// or sweeps any object. This hook is distinct from root enumeration,
    /// which may run after some objects have already moved.
    ///
    /// The hook must not allocate in the GC heap, reenter JavaScript, mutate
    /// registrations or retain the heap reference. Read-only heap access and
    /// owner-managed scalar/cache updates are permitted. Repeated calls are
    /// allowed, including at incremental-mark steps and sweep boundaries.
    fn prepare_collection(&self, _heap: &GcHeap) {}

    /// Drop owner-held references to cells a full collection's marking left
    /// unreached, before the sweep frees them. Mark bits are final: the
    /// ephemeron fixpoint has run. The hook must not allocate, mark, reenter
    /// JavaScript or retain the heap reference; it may only forget entries.
    fn sweep_weak(&self, _heap: &GcHeap) {}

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

type SourceVisitor<'a> = dyn FnMut(&dyn ExtraRootSource) + 'a;

/// Only the registry may dispatch a borrowed source. The callback accepts
/// any source lifetime; no reference can escape into the registry or caller.
#[derive(Clone, Copy)]
struct Entry {
    data: *const (),
    lend: unsafe fn(*const (), &mut SourceVisitor<'_>),
}

impl Entry {
    fn new<S: ExtraRootSource>(source: *const S) -> Self {
        unsafe fn lend<S: ExtraRootSource>(data: *const (), visit: &mut SourceVisitor<'_>) {
            // SAFETY: the matching registration keeps this S alive, and the
            // collector borrows it only for the synchronous callback.
            visit(unsafe { &*data.cast::<S>() });
        }
        Self {
            data: source.cast(),
            lend: lend::<S>,
        }
    }

    fn same_source(&self, other: &Self) -> bool {
        std::ptr::eq(self.data, other.data) && std::ptr::fn_addr_eq(self.lend, other.lend)
    }
}

/// Publication is strictly nested. A scope owns its registry even if the
/// operation moves or drops the heap. No removal capability leaves this module.
#[derive(Default, Clone)]
pub(crate) struct SourceRegistry(std::rc::Rc<std::cell::RefCell<Vec<Entry>>>);

impl SourceRegistry {
    /// Borrowed sources remain live across the entire synchronous body.
    #[inline]
    pub(crate) fn with_source<S: ExtraRootSource, R>(
        self,
        source: &S,
        body: impl FnOnce() -> R,
    ) -> R {
        self.scoped(Entry::new(source), body)
    }

    /// # Safety
    /// The owner stays at its original address during dispatch. Exclusive
    /// access must not overlap a synchronous collection callback.
    #[inline]
    pub(crate) unsafe fn with_owner<S: ExtraRootSource, R>(
        self,
        owner: &mut S,
        body: impl FnOnce(&mut S) -> R,
    ) -> R {
        self.scoped(Entry::new(std::ptr::from_mut(owner)), || body(owner))
    }

    #[inline]
    fn scoped<R>(self, entry: Entry, body: impl FnOnce() -> R) -> R {
        // A duplicate is already covered until after this body returns.
        // Check once at publication, keeping every pause walk linear.
        let mut entries = self.0.borrow_mut();
        if entries.iter().rev().any(|prior| prior.same_source(&entry)) {
            drop(entries);
            return body();
        }
        entries.push(entry);
        drop(entries);
        struct Pop(std::rc::Rc<std::cell::RefCell<Vec<Entry>>>);
        impl Drop for Pop {
            #[inline]
            fn drop(&mut self) {
                self.0.borrow_mut().pop().expect("active root scope");
            }
        }
        let _scope = Pop(self.0);
        body()
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.0.borrow().is_empty()
    }

    #[inline]
    pub(crate) fn contains<S: ExtraRootSource>(&self, source: &S) -> bool {
        let roots = Entry::new(source);
        self.0
            .borrow()
            .iter()
            .rev()
            .any(|entry| entry.same_source(&roots))
    }

    /// Visit each distinct source in publication order without allocating.
    pub(crate) fn for_each_unique(&self, mut visit: impl FnMut(&dyn ExtraRootSource)) {
        for entry in self.0.borrow().iter() {
            // SAFETY: each publication encloses this synchronous walk and
            // the registry borrow prevents changes during the callback.
            unsafe { (entry.lend)(entry.data, &mut visit) };
        }
    }
}

#[cfg(test)]
mod tests {
    use std::panic::{AssertUnwindSafe, catch_unwind};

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
        GcHeap::with_extra_roots(
            &mut heap,
            |heap| heap,
            &source,
            |heap| {
                heap.collect_minor(crate::heap::EmptyRoots).unwrap();
                assert_ne!(before, source.slot.get().offset());
                assert_eq!(source.moves.get(), 1);
                assert_eq!(source.marks.get(), 0);
                heap.start_incremental_mark_phase(&mut |_| {}).unwrap();
                heap.finish_incremental_mark_phase(&mut |_| {}).unwrap();
                heap.sweep_phase();
                assert!(source.marks.get() > 0);
                assert_eq!(
                    heap.read_payload(source.slot.get(), |body| body.payload),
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
        struct Composite<'a>(&'a dyn ExtraRootSource);
        impl ExtraRootSource for Composite<'_> {
            fn trace_extra_roots(&self, _: &mut RootTrace<'_>) {}
            fn process_weak(&self, resolve: &mut dyn FnMut(RawGc) -> Option<RawGc>) {
                self.0.process_weak(resolve);
            }
        }

        let mut heap = GcHeap::new().expect("heap");
        let mut live = heap.alloc(OpaqueLeaf { payload: 11 }).expect("live");
        let original = live;
        let observations = Observations {
            live: Cell::new(live.raw()),
            dead: Cell::new(heap.alloc(OpaqueLeaf { payload: 22 }).expect("dead").raw()),
        };
        let composite = Composite(&observations);
        GcHeap::with_extra_roots(
            &mut heap,
            |h| h,
            &composite,
            |heap| {
                GcHeap::with_extra_roots(
                    heap,
                    |h| h,
                    &composite,
                    |heap| {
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
    fn observation_preparation_precedes_minor_mark_and_sweep_work() {
        use crate::{Gc, test_support::OpaqueLeaf};
        use std::cell::Cell;

        struct Observations {
            pending: Cell<Option<Gc<OpaqueLeaf>>>,
            observed: Cell<u64>,
            preparations: Cell<usize>,
        }
        impl ExtraRootSource for Observations {
            fn prepare_collection(&self, heap: &GcHeap) {
                self.preparations.set(self.preparations.get() + 1);
                if let Some(handle) = self.pending.take() {
                    self.observed
                        .set(heap.read_payload(handle, |body| body.payload));
                }
            }
            fn trace_extra_roots(&self, _visitor: &mut RootTrace<'_>) {
                assert!(
                    self.pending.get().is_none(),
                    "observations must not enter tracing"
                );
            }
        }
        let mut heap = GcHeap::new().expect("heap");
        let source = Observations {
            pending: Cell::new(Some(
                heap.alloc(OpaqueLeaf { payload: 11 }).expect("sample"),
            )),
            observed: Cell::new(0),
            preparations: Cell::new(0),
        };
        struct Composite<'a>(&'a dyn ExtraRootSource);
        impl ExtraRootSource for Composite<'_> {
            fn prepare_collection(&self, heap: &GcHeap) {
                self.0.prepare_collection(heap);
            }
            fn trace_extra_roots(&self, visitor: &mut RootTrace<'_>) {
                self.0.trace_extra_roots(visitor);
            }
        }
        let composite = Composite(&source);
        GcHeap::with_extra_roots(
            &mut heap,
            |h| h,
            &composite,
            |heap| {
                GcHeap::with_extra_roots(
                    heap,
                    |h| h,
                    &composite,
                    |heap| {
                        let mut external = |_visitor: &mut crate::BodyTracer<'_>| {
                            assert!(
                                source.pending.get().is_none(),
                                "prepare before external roots can move"
                            );
                        };
                        heap.collect_minor_with_roots(&mut external)
                            .expect("minor collection");
                        assert_eq!(source.observed.get(), 11);
                        assert_eq!(source.preparations.get(), 1, "one preparation per owner");
                        source.pending.set(Some(
                            heap.alloc(OpaqueLeaf { payload: 22 }).expect("sample"),
                        ));
                        heap.start_incremental_mark_phase(&mut external)
                            .expect("mark start");
                        assert_eq!(source.observed.get(), 22);
                        source.pending.set(Some(
                            heap.alloc(OpaqueLeaf { payload: 30 }).expect("sample"),
                        ));
                        let _ = heap.incremental_mark_step(1);
                        assert_eq!(source.observed.get(), 30);
                        source.pending.set(Some(
                            heap.alloc(OpaqueLeaf { payload: 33 }).expect("sample"),
                        ));
                        heap.finish_incremental_mark_phase(&mut external).unwrap();
                        assert_eq!(source.observed.get(), 33);
                        source.pending.set(Some(
                            heap.alloc_old_diagnostic(OpaqueLeaf { payload: 44 })
                                .expect("sample"),
                        ));
                        heap.sweep_phase();
                        assert_eq!(source.observed.get(), 44);
                        assert!(source.pending.get().is_none());
                    },
                );
            },
        );
        assert!(!heap.has_extra_roots());
    }

    #[test]
    fn nested_duplicates_share_one_publication_and_unwind_in_order() {
        use std::cell::Cell;

        struct Counter(Cell<usize>);
        impl ExtraRootSource for Counter {
            fn trace_extra_roots(&self, _: &mut RootTrace<'_>) {
                self.0.set(self.0.get() + 1);
            }
        }

        let registry = SourceRegistry::default();
        let outer = Counter(Cell::new(0));
        let inner = Counter(Cell::new(0));
        let walk = || {
            registry.for_each_unique(|source| {
                source.trace_extra_roots(&mut RootTrace::Mark(&mut |_| {}));
            })
        };
        registry.clone().with_source(&outer, || {
            registry.clone().with_source(&inner, || {
                registry.clone().with_source(&outer, || {
                    assert_eq!(registry.0.borrow().len(), 2);
                    walk();
                });
                walk();
                assert_eq!((outer.0.get(), inner.0.get()), (2, 2));
            });
            walk();
            assert_eq!((outer.0.get(), inner.0.get()), (3, 2));
        });
        assert!(registry.is_empty());
    }

    #[test]
    fn guard_unregisters_source_on_unwind() {
        let mut heap = GcHeap::new().expect("heap");
        let source = EmptySource;
        let result = catch_unwind(AssertUnwindSafe(|| {
            GcHeap::with_extra_roots(
                &mut heap,
                |h| h,
                &source,
                |heap| {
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
        let registered = OtherSource(1);
        let unrelated = OtherSource(2);

        assert!(!heap.has_extra_root_source(&registered));
        assert!(!heap.has_extra_root_source(&unrelated));
        let moved = GcHeap::with_extra_roots(
            &mut heap,
            |h| h,
            &registered,
            |heap| {
                assert!(heap.has_extra_root_source(&registered));
                assert!(!heap.has_extra_root_source(&unrelated));
                GcHeap::with_extra_roots(
                    heap,
                    |h| h,
                    &unrelated,
                    |heap| {
                        let moved = std::mem::replace(heap, GcHeap::new().unwrap());
                        assert!(moved.has_extra_root_source(&unrelated));
                        assert!(!heap.has_extra_roots());
                        moved
                    },
                )
            },
        );
        assert!(!moved.has_extra_roots());
    }
}
