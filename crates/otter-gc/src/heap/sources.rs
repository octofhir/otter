//! Temporary heap roots for synchronous calls.
//!
//! # Contents
//! - [SourceRegistry] owns active operands independently of the caller's stack.
//! - [Registration] removes one publication on return or unwind.
//! - Branded sessions retain their own typed strong and weak arenas.
//!
//! # Invariants
//! The registry owns a share of every live source. Only the lexical guard
//! can pop it, even when a callback moves the heap. Shared owners appear
//! once in publication order. A fresh owned slot cannot alias a live source.
//! Only small drop-free slots are cached, and inactive slots are never traced.
//! A session exclusively borrows the heap and follows all outer publications.
//!
//! # See also
//! - [crate::extra_roots] defines the marking and relocation passes.

#![forbid(unsafe_code)]

use super::GcHeap;
use crate::ExtraRootSource;
use crate::branded::SessionRoots;
use smallvec::SmallVec;
use std::{any::Any, cell::RefCell, rc::Rc};

type Entry = Rc<dyn ExtraRootSource>;
type Entries = Rc<RefCell<SourceStack>>;

#[derive(Default)]
struct SourceStack {
    active: SmallVec<[Entry; 2]>,
    // A native call and its inner helper can reuse their slots on the
    // next turn. Two entries also cover alternating operand layouts.
    spare: [Option<Rc<dyn Any>>; 2],
}

impl SourceStack {
    #[inline]
    fn slot<S: ExtraRootSource>(&mut self, source: S) -> Rc<S> {
        for spare in &mut self.spare {
            if let Some(slot) = spare.take() {
                match slot.downcast::<S>() {
                    Ok(mut slot) => {
                        *Rc::get_mut(&mut slot).expect("private inactive root slot") = source;
                        return slot;
                    }
                    Err(slot) => *spare = Some(slot),
                }
            }
        }
        Rc::new(source)
    }
}

const MAX_RETAINED_ENTRIES: usize = 4096 / size_of::<Entry>();

#[derive(Default)]
pub(super) struct SourceRegistry {
    entries: Option<Entries>,
    session: Option<Rc<SessionRoots>>,
}

// The guard owns the original stack, so cleanup does not need to project
// back through a caller whose current heap might have changed.
struct Registration<const REUSE: bool>(Entries);

impl<const REUSE: bool> Drop for Registration<REUSE> {
    #[inline]
    fn drop(&mut self) {
        let mut entries = self.0.borrow_mut();
        let slot = entries.active.pop().expect("active root scope");
        if entries.active.is_empty() && entries.active.capacity() > MAX_RETAINED_ENTRIES {
            entries.active.shrink_to_fit();
        }
        if REUSE {
            let previous = entries.spare[0].replace(slot);
            if previous.is_some() {
                entries.spare[1] = previous;
            }
        } else {
            // A shared source can own values with arbitrary destructors.
            drop(entries);
            drop(slot);
        }
    }
}

impl SourceRegistry {
    #[inline]
    fn publish(&mut self, source: Entry) -> Option<Registration<false>> {
        let registry = self.entries.get_or_insert_with(Entries::default);
        let mut entries = registry.borrow_mut();
        if entries
            .active
            .iter()
            .rev()
            .any(|prior| Rc::ptr_eq(prior, &source))
        {
            return None;
        }
        entries.active.push(source);
        Some(Registration(Rc::clone(registry)))
    }

    #[inline]
    pub(super) fn is_empty(&self) -> bool {
        self.active_session().is_none()
            && self
                .entries
                .as_ref()
                .is_none_or(|entries| entries.borrow().active.is_empty())
    }

    #[inline]
    fn contains<S: ExtraRootSource>(&self, source: &S) -> bool {
        let matches = |owner: &dyn Any| {
            owner
                .downcast_ref::<S>()
                .is_some_and(|s| std::ptr::eq(s, source))
        };
        self.active_session()
            .is_some_and(|session| matches(session))
            || self.entries.as_ref().is_some_and(|entries| {
                entries
                    .borrow()
                    .active
                    .iter()
                    .rev()
                    .any(|entry| matches(entry.as_ref()))
            })
    }

    #[inline]
    fn active_session(&self) -> Option<&SessionRoots> {
        self.session.as_deref().filter(|roots| roots.active())
    }

    /// Visit each distinct source in publication order without allocating.
    pub(super) fn for_each_unique(&self, mut visit: impl FnMut(&dyn ExtraRootSource)) {
        if let Some(entries) = &self.entries {
            for entry in &entries.borrow().active {
                visit(entry.as_ref());
            }
        }
        if let Some(roots) = self.active_session() {
            visit(roots);
        }
    }
}

impl GcHeap {
    pub(crate) fn session_roots(&mut self) -> Rc<SessionRoots> {
        Rc::clone(self.extra_roots.session.get_or_insert_with(Rc::default))
    }

    /// Keep small, drop-free operands in reusable storage. Both the mutator
    /// and collector access the same cells through shared borrows.
    #[inline]
    pub fn with_owned_roots<O, S: ExtraRootSource, R>(
        owner: &mut O,
        heap: fn(&mut O) -> &mut GcHeap,
        source: S,
        body: impl FnOnce(&mut O, &S) -> R,
    ) -> R {
        const {
            assert!(size_of::<S>() <= 128 && !std::mem::needs_drop::<S>());
        }
        let registry = heap(owner)
            .extra_roots
            .entries
            .get_or_insert_with(Entries::default);
        let mut entries = registry.borrow_mut();
        let slot = entries.slot(source);
        entries.active.push(slot.clone());
        drop(entries);
        let _registration = Registration::<true>(Rc::clone(registry));
        body(owner, &slot)
    }

    /// Publish an independently owned source for a synchronous operation.
    /// Publishing the same allocation recursively leaves its outer guard in charge.
    #[inline]
    pub fn with_shared_roots<O, S: ExtraRootSource, R>(
        owner: &mut O,
        heap: fn(&mut O) -> &mut GcHeap,
        source: Rc<S>,
        body: impl FnOnce(&mut O, &S) -> R,
    ) -> R {
        let _registration = heap(owner).extra_roots.publish(source.clone());
        body(owner, &source)
    }

    /// Whether any temporary operand source or branded session is active.
    #[must_use]
    pub fn has_extra_roots(&self) -> bool {
        !self.extra_roots.is_empty()
    }

    /// Whether `roots` is already registered as this exact source.
    ///
    /// A caller that needs one particular owner (rather than merely any
    /// transient root provider) uses this to avoid both an unsound false
    /// positive and a duplicate registration. The comparison checks both
    /// the data address and the concrete source type.
    #[must_use]
    pub fn has_extra_root_source<S: crate::ExtraRootSource>(&self, source: &S) -> bool {
        self.extra_roots.contains(source)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extra_roots::RootTrace;
    use std::cell::Cell;

    struct Counter(Cell<usize>);
    impl ExtraRootSource for Counter {
        fn trace_extra_roots(&self, _: &mut RootTrace<'_>) {
            self.0.set(self.0.get() + 1);
        }
    }

    #[test]
    fn owned_calls_keep_nested_roots_distinct_and_reuse_only_inactive_slots() {
        let mut heap = GcHeap::new().unwrap();
        let walk = |heap: &GcHeap| {
            heap.extra_roots.for_each_unique(|source| {
                source.trace_extra_roots(&mut RootTrace::Mark(&mut |_| {}));
            });
        };
        let second = Cell::new(0);
        let first = GcHeap::with_owned_roots(
            &mut heap,
            |h| h,
            Counter(Cell::new(0)),
            |heap, outer| {
                assert!(heap.has_extra_root_source(outer));
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    GcHeap::with_owned_roots(
                        heap,
                        |h| h,
                        Counter(Cell::new(1)),
                        |heap, inner| {
                            assert!(!std::ptr::eq(inner, outer));
                            second.set(std::ptr::from_ref(inner).addr());
                            walk(heap);
                            assert_eq!(inner.0.get(), 2);
                            panic!("native failed");
                        },
                    );
                }));
                assert!(result.is_err());
                walk(heap);
                assert_eq!(outer.0.get(), 2);
                std::ptr::from_ref(outer).addr()
            },
        );
        assert!(!heap.has_extra_roots());
        GcHeap::with_owned_roots(
            &mut heap,
            |h| h,
            Counter(Cell::new(0)),
            |heap, slot| {
                assert_eq!(std::ptr::from_ref(slot).addr(), first);
                walk(heap);
                assert_eq!(slot.0.get(), 1);
                GcHeap::with_owned_roots(
                    heap,
                    |h| h,
                    Counter(Cell::new(0)),
                    |_, inner| {
                        assert_eq!(std::ptr::from_ref(inner).addr(), second.get());
                        assert_eq!(inner.0.get(), 0);
                    },
                );
            },
        );
        assert!(!heap.has_extra_roots());
    }

    #[test]
    fn session_uses_typed_storage_and_keeps_outer_sources_visible() {
        use crate::{test_support::OpaqueLeaf, with_gc_session};
        let mut heap = GcHeap::new().unwrap();
        let retained = heap.session_roots();
        with_gc_session(&mut heap, |_| assert!(retained.active()));
        assert!(heap.extra_roots.entries.is_none());
        assert!(!heap.has_extra_roots());
        let outer = Rc::new(Counter(Cell::new(0)));
        GcHeap::with_shared_roots(
            &mut heap,
            |h| h,
            outer.clone(),
            |heap, _| {
                with_gc_session(heap, |mut session| {
                    assert!(retained.active());
                    let root = session.alloc(OpaqueLeaf { payload: 22 }).unwrap();
                    session.collect_minor().unwrap();
                    assert_eq!(root.read(&session, |leaf| leaf.payload), 22);
                    assert!(outer.0.get() > 0);
                });
                assert!(!retained.active());
                assert!(heap.has_extra_root_source(&*outer));
            },
        );
        assert!(!heap.has_extra_roots());
    }

    #[test]
    fn first_field_and_container_share_an_address_but_not_a_registration() {
        #[repr(transparent)]
        struct Inner(u8);
        #[repr(C)]
        struct Outer(Inner);
        impl ExtraRootSource for Inner {
            fn trace_extra_roots(&self, _: &mut RootTrace<'_>) {}
        }
        impl ExtraRootSource for Outer {
            fn trace_extra_roots(&self, _: &mut RootTrace<'_>) {}
        }

        assert_eq!(size_of::<Entry>(), 2 * size_of::<usize>());
        assert_eq!(size_of::<Option<Registration<false>>>(), size_of::<usize>());
        let mut heap = GcHeap::new().unwrap();
        GcHeap::with_owned_roots(
            &mut heap,
            |h| h,
            Outer(Inner(1)),
            |heap, owner| {
                assert!(std::ptr::addr_eq(owner, &owner.0));
                assert!(heap.has_extra_root_source(owner));
                assert!(!heap.has_extra_root_source(&owner.0));
            },
        );
    }

    #[test]
    fn nested_duplicates_share_one_publication_and_unwind_in_order() {
        let mut heap = GcHeap::new().unwrap();
        assert!(heap.extra_roots.entries.is_none());
        let outer = Rc::new(Counter(Cell::new(0)));
        let inner = Rc::new(Counter(Cell::new(0)));
        let walk = |heap: &GcHeap| {
            heap.extra_roots.for_each_unique(|source| {
                source.trace_extra_roots(&mut RootTrace::Mark(&mut |_| {}));
            })
        };
        GcHeap::with_shared_roots(
            &mut heap,
            |h| h,
            outer.clone(),
            |heap, _| {
                GcHeap::with_shared_roots(
                    heap,
                    |h| h,
                    inner.clone(),
                    |heap, _| {
                        GcHeap::with_shared_roots(
                            heap,
                            |h| h,
                            outer.clone(),
                            |heap, _| {
                                let entries = heap.extra_roots.entries.as_ref().unwrap();
                                assert_eq!(entries.borrow().active.len(), 2);
                                assert!(!entries.borrow().active.spilled());
                                assert_eq!(Rc::strong_count(entries), 3);
                                walk(heap);
                            },
                        );
                        walk(heap);
                        assert_eq!((outer.0.get(), inner.0.get()), (2, 2));
                    },
                );
                walk(heap);
                assert_eq!((outer.0.get(), inner.0.get()), (3, 2));
            },
        );
        assert!(!heap.has_extra_roots());
    }

    #[test]
    fn independent_registries_can_resume_out_of_publication_order() {
        let first = Rc::new(Counter(Cell::new(0)));
        let second = Rc::new(Counter(Cell::new(0)));
        let mut left = SourceRegistry::default();
        let mut right = SourceRegistry::default();
        let left_guard = left.publish(first.clone()).unwrap();
        let right_guard = right.publish(second.clone()).unwrap();
        drop(left_guard);
        assert!(left.is_empty());
        assert!(right.contains(&*second));
        assert!(!right.contains(&*first));
        right.for_each_unique(|source| {
            source.trace_extra_roots(&mut RootTrace::Mark(&mut |_| {}));
        });
        assert_eq!((first.0.get(), second.0.get()), (0, 1));
        drop(right_guard);
        assert!(right.is_empty());
    }

    #[test]
    fn large_root_stack_is_released_only_on_last_pop() {
        let mut registry = SourceRegistry::default();
        let roots = (0..=MAX_RETAINED_ENTRIES)
            .map(|_| Rc::new(Counter(Cell::new(0))))
            .collect::<Vec<_>>();
        let mut guards = roots
            .iter()
            .map(|owner| registry.publish(owner.clone()).unwrap())
            .collect::<Vec<_>>();
        let entries = registry.entries.as_ref().unwrap();
        let peak = entries.borrow().active.capacity();
        assert!(peak > MAX_RETAINED_ENTRIES);
        while guards.len() > 1 {
            guards.pop();
        }
        assert_eq!(entries.borrow().active.capacity(), peak);
        registry.for_each_unique(|source| {
            source.trace_extra_roots(&mut RootTrace::Mark(&mut |_| {}));
        });
        assert_eq!(roots[0].0.get(), 1);
        assert!(roots[1..].iter().all(|source| source.0.get() == 0));
        drop(guards);
        assert!(registry.is_empty());
        assert!(!entries.borrow().active.spilled());
    }
}
