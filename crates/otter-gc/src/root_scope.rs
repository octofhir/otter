//! Scoped registry for composite VM roots. Use typed locals in
//! [`crate::HandleScope`] for individual GC handles.
//!
//! # Contents
//! - [`RootScope`] — RAII guard registered as a frame-root scope marker.
//! - [`ErasedSlotTracer`] — type-erased per-slot tracer callback.
//!
//! # Invariants
//! - Every registered slot pointer must outlive the scope (the scope is
//!   popped in `Drop`, tracing happens synchronously during GC pauses).
//! - A scope owns a unique id in shared registry storage. Its destructor
//!   cannot dereference a moved or dropped heap. An early drop removes only
//!   that scope's slots. A dispatch checkpoint also discards leaked children.
//! - Only the most recently opened scope can append slots. Ordinary LIFO
//!   release truncates the slot vector in constant time.
//!
//! # See also
//! - [`crate::frame_roots`] — the provider registry and slot stack this
//!   builds on.

use crate::compressed::RawGc;
use crate::heap::GcHeap;

/// Type-erased tracer for one rooted slot: forwards every `RawGc` the
/// slot transitively holds *in place*.
///
/// # Safety
/// Implementations cast the erased pointer back to the concrete slot
/// type; callers must register the matching pointer/tracer pair.
pub type ErasedSlotTracer = unsafe fn(*mut (), &mut dyn FnMut(*mut RawGc));

struct Slot {
    address: *mut (),
    tracer: ErasedSlotTracer,
}

#[derive(Default)]
struct Slots {
    serial: u64,
    // (identity, first slot). Each live scope owns one contiguous range.
    ranges: Vec<(u64, usize)>,
    entries: Vec<Slot>,
}

#[derive(Clone, Default)]
pub(crate) struct ScopeRegistry(std::rc::Rc<std::cell::RefCell<Slots>>);

impl ScopeRegistry {
    pub(crate) fn checkpoint(&self) -> u64 {
        self.0.borrow().serial
    }

    pub(crate) fn restore(&self, serial: u64) {
        let mut slots = self.0.borrow_mut();
        if slots.ranges.last().is_none_or(|&(id, _)| id <= serial) {
            return;
        }
        let first = slots.ranges.partition_point(|&(id, _)| id <= serial);
        let base = slots.ranges[first].1;
        slots.entries.truncate(base);
        slots.ranges.truncate(first);
    }

    pub(crate) fn len(&self) -> usize {
        self.0.borrow().ranges.len()
    }

    pub(crate) fn open(&self) -> RootScope {
        let mut slots = self.0.borrow_mut();
        let id = slots
            .serial
            .checked_add(1)
            .expect("root scope identity exhausted");
        slots.serial = id;
        let base = slots.entries.len();
        slots.ranges.push((id, base));
        RootScope {
            registry: self.clone(),
            id,
        }
    }

    pub(crate) fn trace(&self, visitor: &mut dyn FnMut(*mut RawGc)) {
        for slot in &self.0.borrow().entries {
            // SAFETY: registration requires a stationary, writable slot of
            // the tracer's type until removal. This walk runs during a pause.
            unsafe { (slot.tracer)(slot.address, visitor) };
        }
    }

    fn close(&self, id: u64) {
        let mut slots = self.0.borrow_mut();
        if let Some(&(last, base)) = slots.ranges.last()
            && last == id
        {
            slots.ranges.pop();
            slots.entries.truncate(base);
            return;
        }
        // A dispatch checkpoint may already have withdrawn this scope.
        let Ok(index) = slots.ranges.binary_search_by_key(&id, |&(owner, _)| owner) else {
            return;
        };
        let (_, start) = slots.ranges.remove(index);
        let end = slots.ranges[index].1;
        slots.entries.drain(start..end);
        for (_, base) in &mut slots.ranges[index..] {
            *base -= end - start;
        }
    }
}

/// An operation's temporary slots. Prefer typed [crate::HandleScope] for
/// standalone GC handles. Erased slots require the explicit safety contract.
#[must_use]
pub struct RootScope {
    registry: ScopeRegistry,
    id: u64,
}

impl RootScope {
    /// Open one range in the heap's registry.
    pub fn new(heap: &mut GcHeap) -> Self {
        heap.open_root_scope()
    }

    /// Root an arbitrary slot with a matching type-erased tracer.
    ///
    /// # Safety
    /// `slot` must outlive this scope and `tracer` must interpret it at
    /// its concrete type.
    pub unsafe fn add_erased(&mut self, slot: *mut (), tracer: ErasedSlotTracer) {
        let mut slots = self.registry.0.borrow_mut();
        assert_eq!(
            slots.ranges.last().map(|&(owner, _)| owner),
            Some(self.id),
            "slot registration requires the current root scope"
        );
        slots.entries.push(Slot {
            address: slot,
            tracer,
        });
    }
}

impl Drop for RootScope {
    fn drop(&mut self) {
        self.registry.close(self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scopes_survive_heap_moves_and_keep_independent_registration_ranges() {
        let mut heap = GcHeap::new().unwrap();
        unsafe fn trace_pair(slot: *mut (), visitor: &mut dyn FnMut(*mut RawGc)) {
            // SAFETY: both registrations below supply live two-word arrays.
            for word in unsafe { &mut *slot.cast::<[RawGc; 2]>() } {
                visitor(word);
            }
        }
        let mut a = [RawGc::NULL; 2];
        let mut b = [RawGc::NULL; 2];
        let expected = b.as_mut_ptr();
        let mut outer = RootScope::new(&mut heap);
        let mut inner;
        // SAFETY: both arrays remain live and stationary until removal.
        unsafe {
            outer.add_erased(a.as_mut_ptr().cast(), trace_pair);
            inner = RootScope::new(&mut heap);
            inner.add_erased(expected.cast(), trace_pair);
        }
        let moved = Box::new(heap);
        drop(outer);
        let mut count = 0;
        moved.trace_frame_root_providers(&mut |slot| {
            assert_eq!(slot, expected.wrapping_add(count));
            count += 1;
        });
        assert_eq!(count, 2);
        drop(moved);
        drop(inner);
    }
}
