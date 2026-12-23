//! Active interpreter frame-root providers.
//!
//! # Contents
//! - [`FrameRoots`] — safe trait implemented by VM-owned frame-stack tracers.
//! - [`RootRelocator`] forwards typed roots without exposing their addresses.
//! - [`FrameRootProviders`] — LIFO registry of active dispatch-loop stacks.
//!
//! # Invariants
//! - Providers are pushed on dispatch-loop entry and popped before the
//!   provider object goes out of scope.
//! - Root tracing happens during a stop-the-world GC pause.
//! - Only the scoped heap entry publishes a borrowed stack. The registry
//!   and its cleanup guard never hand a provider pointer to the VM.
//!
//! # See also
//! - [`crate::heap::GcHeap::with_frame_roots`]

use crate::GcEdge;
use crate::compressed::RawGc;
use std::cell::Cell;

/// Safe callback surface for VM-owned active frame stacks.
pub trait FrameRoots {
    /// Report copies of strong edges without lending storage to the marker.
    fn mark(&self, visit: &mut dyn FnMut(GcEdge));

    /// Reload and replace the same roots under exclusive storage borrows.
    fn relocate(&self, relocator: &mut RootRelocator<'_>);
}

/// A synchronous nursery forwarding pass. Only the collector can create one.
/// The worker sees a temporary cell, never the owner's slot or tagged word.
pub struct RootRelocator<'a> {
    visit: &'a mut dyn FnMut(&Cell<RawGc>),
}

impl<'a> RootRelocator<'a> {
    pub(crate) fn new(visit: &'a mut dyn FnMut(&Cell<RawGc>)) -> Self {
        Self { visit }
    }

    /// Return the current offset of a classified strong edge. Typed handles
    /// and VM tagged words rebuild their own representations from this copy.
    #[doc(hidden)]
    #[inline]
    pub fn forward(&mut self, edge: GcEdge) -> u32 {
        let target = Cell::new(edge.raw());
        (self.visit)(&target);
        target.get().0
    }
}

/// Registry of active frame stacks.
#[derive(Default)]
pub struct FrameRootProviders {
    providers: Vec<*const dyn FrameRoots>,
}

/// Dispatch depth to restore on return or unwind.
pub(crate) struct Checkpoint {
    frames: usize,
}

impl FrameRootProviders {
    /// Create an empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn push(&mut self, provider: &(dyn FrameRoots + 'static)) {
        self.providers.push(provider);
    }

    pub(crate) fn checkpoint(&self) -> Checkpoint {
        Checkpoint {
            frames: self.providers.len(),
        }
    }

    pub(crate) fn pop_to(&mut self, checkpoint: &Checkpoint) {
        self.providers.truncate(checkpoint.frames);
    }

    fn active(&self) -> impl Iterator<Item = &dyn FrameRoots> {
        self.providers.iter().map(|provider| {
            // SAFETY: the dispatch guard bounds the lifetime of every
            // registered stack, and tracing is synchronous during a pause.
            unsafe { &**provider }
        })
    }

    pub(crate) fn mark(&self, visit: &mut dyn FnMut(GcEdge)) {
        for stack in self.active() {
            stack.mark(visit);
        }
    }

    pub(crate) fn relocate(&self, visit: &mut dyn FnMut(&Cell<RawGc>)) {
        let mut relocator = RootRelocator::new(visit);
        for stack in self.active() {
            stack.relocate(&mut relocator);
        }
    }

    /// Number of active providers.
    #[must_use]
    pub fn len(&self) -> usize {
        self.providers.len()
    }

    /// Whether the provider stack is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.providers.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ExtraRootSource, GcHeap, RootTrace};
    use std::cell::Cell;
    use std::panic::{AssertUnwindSafe, catch_unwind};

    struct Owner(GcHeap);
    impl ExtraRootSource for Owner {
        fn trace_extra_roots(&self, _: &mut RootTrace<'_>) {}
    }

    #[derive(Default)]
    struct Frames(Cell<usize>);
    impl FrameRoots for Frames {
        fn mark(&self, _: &mut dyn FnMut(GcEdge)) {}
        fn relocate(&self, _: &mut RootRelocator<'_>) {
            self.0.set(self.0.get() + 1);
        }
    }

    #[test]
    fn nested_unwind_removes_only_the_inner_registration() {
        let mut owner = Owner(GcHeap::new().unwrap());
        let mut outer = Frames::default();
        let mut inner = Frames::default();
        // SAFETY: neither scope replaces the heap or stack, and the test
        // tracers only count synchronous visits without exposing any slots.
        unsafe {
            GcHeap::with_frame_roots(
                &mut owner,
                &mut outer,
                |o| &mut o.0,
                |owner, _| {
                    let result = catch_unwind(AssertUnwindSafe(|| {
                        GcHeap::with_frame_roots(
                            owner,
                            &mut inner,
                            |o| &mut o.0,
                            |owner, _| {
                                owner.0.collect_minor(crate::EmptyRoots).unwrap();
                                panic!("inner");
                            },
                        );
                    }));
                    assert!(result.is_err());
                    assert!(owner.0.has_extra_roots());
                    owner.0.collect_minor(crate::EmptyRoots).unwrap();
                },
            );
        }
        assert_eq!(outer.0.get(), 2);
        assert_eq!(inner.0.get(), 1);
        assert!(!owner.0.has_frame_root_providers());
        assert!(!owner.0.has_extra_roots());
    }
}
