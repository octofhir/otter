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
//! - A root scope occupies one marker entry in the provider stack; its slots
//!   live in one registry-owned slot stack tagged with that marker depth.
//!   Slots are appended in non-decreasing owner depth, so popping to a depth
//!   removes exactly the trailing slots of every scope at or above it.
//! - Both stacks keep their capacity across pops: opening a scope and rooting
//!   slots performs no heap allocation once the stacks have grown.
//! - Root tracing happens during a stop-the-world GC pause.
//! - Only the scoped heap entry publishes a borrowed stack. The registry
//!   and its cleanup guard never hand a provider pointer to the VM.
//!
//! # See also
//! - [`crate::heap::GcHeap::with_frame_roots`]
//! - [`crate::root_scope`] — the RAII scope over the slot stack.

use crate::compressed::RawGc;
use crate::root_scope::ErasedSlotTracer;

/// Safe callback surface for VM-owned active frame stacks.
pub trait FrameRoots {
    /// Visit every mutable raw root slot reachable from this active frame stack.
    fn trace(&self, visitor: &mut dyn FnMut(*mut RawGc));
}

/// One slot rooted by an open root scope.
#[derive(Clone, Copy)]
struct ScopeSlot {
    /// Provider-stack index of the owning scope marker.
    owner: usize,
    slot: *mut (),
    tracer: ErasedSlotTracer,
}

/// LIFO registry of active frame-stack root providers.
#[derive(Default)]
pub struct FrameRootProviders {
    /// `None` marks an open root scope whose slots live in `scope_slots`.
    providers: Vec<Option<*const dyn FrameRoots>>,
    scope_slots: Vec<ScopeSlot>,
}

impl FrameRootProviders {
    /// Create an empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Publish the stack until the enclosing dispatch scope returns.
    pub(crate) fn push(&mut self, provider: &mut (dyn FrameRoots + 'static)) {
        self.providers.push(Some(provider));
    }

    /// Push one root-scope marker and return the new stack depth.
    pub(crate) fn push_scope(&mut self) -> usize {
        self.providers.push(None);
        self.providers.len()
    }

    /// Root `slot` for the scope marker at provider index `owner`.
    pub(crate) fn push_scope_slot(
        &mut self,
        owner: usize,
        slot: *mut (),
        tracer: ErasedSlotTracer,
    ) {
        debug_assert!(matches!(self.providers.get(owner), Some(None)));
        debug_assert!(
            self.scope_slots
                .last()
                .is_none_or(|last| last.owner <= owner),
            "an outer root scope must not add slots while an inner scope is open"
        );
        self.scope_slots.push(ScopeSlot {
            owner,
            slot,
            tracer,
        });
    }

    /// Pop entries back down to `depth`.
    pub(crate) fn pop_to(&mut self, depth: usize) {
        debug_assert!(depth <= self.providers.len());
        self.providers.truncate(depth);
        while self
            .scope_slots
            .last()
            .is_some_and(|slot| slot.owner >= depth)
        {
            self.scope_slots.pop();
        }
    }

    /// Visit every registered provider in registration order, then every
    /// scoped slot.
    pub fn trace(&self, visitor: &mut dyn FnMut(*mut RawGc)) {
        for provider in self.providers.iter().flatten() {
            // SAFETY: providers are pushed only for lexical scopes where the
            // pointed-to `FrameRoots` object remains alive, and GC root tracing
            // runs synchronously before the matching pop.
            unsafe { (&**provider).trace(visitor) };
        }
        for slot in &self.scope_slots {
            // SAFETY: `RootScope`'s contract — every registered slot outlives
            // its scope, and the tracer matches the slot type.
            unsafe { (slot.tracer)(slot.slot, visitor) };
        }
    }

    /// Number of currently registered providers and root-scope markers.
    #[must_use]
    pub fn len(&self) -> usize {
        self.providers.len()
    }

    /// `true` when no providers or root scopes are registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.providers.is_empty()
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
