//! Roots retained across activations of a runtime turn.
//!
//! # Contents
//! [TurnRoots] owns the pending throw, async context and iteration
//! anchors. [Interpreter] reads and updates that same storage across re-entry.
//!
//! # Invariants
//! The heap walks the live words even without an active interpreter stack.
//! After a collecting call, reload an anchor by index before using its value.
//!
//! # See also
//! [super::HeapRoots] and [crate::ActivationStack].

#![forbid(unsafe_code)]

use super::HeapRoots;
use crate::{Interpreter, Value};

/// Owned values that can outlive an individual activation. The heap borrows
/// these exclusively during relocation. Throwing undefined is distinct from
/// no pending throw.
#[derive(Default)]
pub(crate) struct TurnRoots {
    pub(crate) thrown: Option<Value>,
    pub(crate) async_context: Value,
    pub(crate) anchors: Vec<Value>,
}

impl TurnRoots {
    /// The code cache and collector use the same set of retained values.
    pub(crate) fn values(&self) -> impl Iterator<Item = &Value> {
        self.thrown
            .iter()
            .chain([&self.async_context])
            .chain(&self.anchors)
    }

    pub(super) fn relocate(&mut self, pass: &mut otter_gc::RootRelocator<'_>) {
        let Self {
            thrown,
            async_context,
            anchors,
        } = self;
        for value in thrown.iter_mut().chain([async_context]).chain(anchors) {
            value.relocate_root(pass);
        }
    }
}

impl Interpreter {
    #[inline]
    fn turn_roots(&self) -> &TurnRoots {
        &HeapRoots::of(&self.gc_heap).turn
    }

    #[inline]
    fn turn_roots_mut(&mut self) -> &mut TurnRoots {
        &mut self.gc_heap.isolate_roots_mut::<HeapRoots>().turn
    }

    /// The async context jobs queued from here inherit.
    #[must_use]
    pub fn async_context(&self) -> Value {
        self.turn_roots().async_context
    }

    /// Replace the async context. Callers restore the previous value
    /// themselves; the interpreter never unwinds it on their behalf.
    pub fn set_async_context(&mut self, value: Value) {
        self.turn_roots_mut().async_context = value;
    }

    /// Inspect the heap-owned stack between collecting operations.
    #[must_use]
    pub(crate) fn iteration_anchors_for_trace(&self) -> &[Value] {
        &self.turn_roots().anchors
    }

    /// Push a value onto the iteration-anchor stack. Returns the
    /// new stack depth so the matching pop can sanity-check.
    pub(crate) fn push_iteration_anchor(&mut self, value: Value) -> usize {
        let anchors = &mut self.turn_roots_mut().anchors;
        anchors.push(value);
        anchors.len()
    }

    /// Pop entries back down to the depth captured at push time.
    pub(crate) fn pop_iteration_anchors_to(&mut self, depth: usize) {
        self.turn_roots_mut().anchors.truncate(depth);
    }

    /// Overwrite an existing iteration-anchor slot. Used by loops that
    /// carry a *mutating* rooted value (an accumulator, the current
    /// element) across a reentrant callback: the slot is refreshed
    /// before each callback so a moving scavenge rewrites the live
    /// value, and read back afterwards via [`Self::iteration_anchor`].
    pub(crate) fn set_iteration_anchor(&mut self, index: usize, value: Value) {
        self.turn_roots_mut().anchors[index] = value;
    }

    /// Read an iteration-anchor slot back after a reentrant callback —
    /// a moving scavenge rewrites the slot in place, so this returns the
    /// relocated handle.
    #[must_use]
    pub(crate) fn iteration_anchor(&self, index: usize) -> Value {
        self.turn_roots().anchors[index]
    }

    /// Let tests verify root ownership without consuming the pending exception.
    #[cfg(test)]
    pub(crate) fn pending_uncaught_throw(&self) -> Option<Value> {
        self.turn_roots().thrown
    }

    /// Consume the pending uncaught-throw payload, if any. Embedder
    /// callers that catch a `VmError::Uncaught` at a sync entry
    /// point use this to recover the original thrown
    /// [`Value`] (an `Error` instance, a string, etc.) instead of
    /// the lossy `Display` rendering carried by the `VmError`.
    pub fn take_pending_uncaught_throw(&mut self) -> Option<Value> {
        self.turn_roots_mut().thrown.take()
    }

    /// Keep the original thrown value rooted across a native return.
    /// [`crate::NativeError::Thrown`] carries only a display string.
    /// The host consumes this slot with [`Self::take_pending_uncaught_throw`].
    pub fn set_pending_uncaught_throw(&mut self, value: Value) {
        self.turn_roots_mut().thrown = Some(value);
    }
}
