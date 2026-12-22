//! Active interpreter frame-root providers and scoped root slots.
//!
//! # Contents
//! - [`FrameRoots`] — safe trait implemented by VM-owned frame-stack tracers.
//! - [`FrameRootProviders`] — LIFO registry of active dispatch-loop stacks and
//!   of the slots declared by open [`crate::RootScope`]s.
//!
//! # Invariants
//! - Providers are pushed on dispatch-loop entry and popped before the
//!   provider object goes out of scope.
//! - Scoped slots have independent, monotonic ownership. A dispatch
//!   checkpoint removes any scope opened inside the borrowed turn.
//! - Only frame providers carry addresses of interpreter stacks.
//!   Scope guards own a registry reference and never address the heap.
//! - Root tracing happens during a stop-the-world GC pause.
//! - Only the scoped heap entry publishes a borrowed stack. The registry
//!   and its cleanup guard never hand a provider pointer to the VM.
//!
//! # See also
//! - [`crate::heap::GcHeap::with_frame_roots`]
//! - [`crate::root_scope`] — the RAII scope over the slot stack.

use crate::compressed::RawGc;
use crate::root_scope::{RootScope, ScopeRegistry};

/// Safe callback surface for VM-owned active frame stacks.
pub trait FrameRoots {
    /// Visit every mutable raw root slot reachable from this active frame stack.
    fn trace(&self, visitor: &mut dyn FnMut(*mut RawGc));
}

/// Registry of active frame stacks and temporary slots.
#[derive(Default)]
pub struct FrameRootProviders {
    providers: Vec<*const dyn FrameRoots>,
    slots: ScopeRegistry,
}

/// Restores borrowed providers and slots independently, even when a
/// temporary scope was closed out of order.
pub(crate) struct Checkpoint {
    frames: usize,
    slots: u64,
}

impl FrameRootProviders {
    /// Create an empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn push(&mut self, provider: &mut (dyn FrameRoots + 'static)) {
        self.providers.push(provider);
    }

    pub(crate) fn open_scope(&self) -> RootScope {
        self.slots.open()
    }

    pub(crate) fn checkpoint(&self) -> Checkpoint {
        Checkpoint {
            frames: self.providers.len(),
            slots: self.slots.checkpoint(),
        }
    }

    pub(crate) fn pop_to(&mut self, checkpoint: &Checkpoint) {
        self.providers.truncate(checkpoint.frames);
        self.slots.restore(checkpoint.slots);
    }

    /// Visit registered frame stacks first, followed by temporary slots.
    pub fn trace(&self, visitor: &mut dyn FnMut(*mut RawGc)) {
        for provider in &self.providers {
            // SAFETY: the dispatch guard bounds the lifetime of every
            // registered stack, and tracing is synchronous during a pause.
            unsafe { (&**provider).trace(visitor) };
        }
        self.slots.trace(visitor);
    }

    /// Number of active providers and slot scopes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.providers.len() + self.slots.len()
    }

    /// Whether there are no frame or temporary roots.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.providers.is_empty() && self.slots.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ExtraRootSource, GcHeap, RootSet};
    use std::cell::Cell;
    use std::panic::{AssertUnwindSafe, catch_unwind};

    struct Owner(GcHeap);
    impl ExtraRootSource for Owner {
        fn visit_extra_roots(&self, _: RootSet, _: &mut dyn FnMut(*mut RawGc)) {}
    }

    #[derive(Default)]
    struct Frames(Cell<usize>);
    impl FrameRoots for Frames {
        fn trace(&self, _: &mut dyn FnMut(*mut RawGc)) {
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
                                owner.0.trace_frame_root_providers(&mut |_| {});
                                panic!("inner");
                            },
                        );
                    }));
                    assert!(result.is_err());
                    assert!(owner.0.has_extra_roots());
                    owner.0.trace_frame_root_providers(&mut |_| {});
                },
            );
        }
        assert_eq!(outer.0.get(), 2);
        assert_eq!(inner.0.get(), 1);
        assert!(!owner.0.has_frame_root_providers());
        assert!(!owner.0.has_extra_roots());
    }
}
