//! Scoped GC rooting: an RAII guard that keeps a set of stack-local
//! handles forwarded across every collection inside a lexical scope.
//!
//! This is the intended replacement for the ad-hoc rooting patterns that
//! have accumulated around allocation call sites (`*_with_roots` closure
//! twins, hand-rolled [`crate::FrameRoots`] providers, re-fetch-from-slot
//! dances): declare the live locals once at scope entry, then allocate
//! freely — a moving collection rewrites the locals in place.
//!
//! ```ignore
//! let mut scope = RootScope::new(&mut heap);
//! // SAFETY: `obj` and `val` outlive `scope` (declared before it).
//! unsafe {
//!     scope.add_raw_slot(&mut obj as *mut Gc<Body> as *mut RawGc);
//!     scope.add_erased(&mut val as *mut _ as *mut (), trace_value_erased);
//! }
//! // ... allocations; `obj` / `val` stay current ...
//! drop(scope); // provider popped
//! ```
//!
//! Higher-level crates wrap the two `unsafe` entry points in typed
//! helpers/macros (otter-vm's `Value` tracer cannot live here — the value
//! representation is a VM concern).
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

/// Tracer for a slot that is itself a bare GC handle (`Gc<T>` /
/// `RawGc`): the slot pointer *is* the root slot.
///
/// # Safety
/// `slot` must point at a live `RawGc`-representable handle.
pub unsafe fn trace_raw_handle_slot(slot: *mut (), visitor: &mut dyn FnMut(*mut RawGc)) {
    visitor(slot.cast::<RawGc>());
}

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

    /// Root a slot that is a bare GC handle (`Gc<T>`, `RawGc`, or any
    /// `#[repr(transparent)]` wrapper around one).
    ///
    /// # Safety
    /// `slot` must point at such a handle and outlive this scope.
    pub unsafe fn add_raw_slot(&mut self, slot: *mut RawGc) {
        // SAFETY: forwarded from this function's contract.
        unsafe { self.add_erased(slot.cast::<()>(), trace_raw_handle_slot) };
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
        let mut a = RawGc::NULL;
        let mut b = RawGc::NULL;
        let mut outer = RootScope::new(&mut heap);
        let mut inner;
        // SAFETY: both words remain live and stationary until removal.
        unsafe {
            outer.add_raw_slot(&mut a);
            inner = RootScope::new(&mut heap);
            inner.add_raw_slot(&mut b);
        }
        let moved = Box::new(heap);
        drop(outer);
        let mut count = 0;
        moved.trace_frame_root_providers(&mut |slot| {
            assert_eq!(slot, std::ptr::addr_of_mut!(b));
            count += 1;
        });
        assert_eq!(count, 1);
        drop(moved);
        drop(inner);
    }
}
