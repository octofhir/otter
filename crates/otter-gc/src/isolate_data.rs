//! Per-isolate embedder state the heap owns and roots.
//!
//! Some isolate state has to be reachable from code that holds only the
//! heap: native leaves called from generated code, heap-only define paths
//! and the GC's own root walk. The heap therefore owns one embedder value,
//! typed by the embedder, and hands it back by type through `&GcHeap` and
//! `&mut GcHeap`. The VM keeps its property-name interner and the canonical
//! key strings there.
//!
//! # Contents
//! - [`IsolateRoots`] owns typed roots that can move during a scavenge.
//! - [`IsolateData`] — the embedder value's contract: its strong old-space
//!   handles and collection maintenance.
//! - [`IsolateDataSlot`] — the heap's owned slot: the value plus the type it
//!   was installed as.
//!
//! # Invariants
//! - A heap holds at most one value, installed once; it lives exactly as
//!   long as the heap.
//! - The value is boxed, so its address and the addresses of the boxes it
//!   owns are stable for the heap's life: generated code may embed them.
//! - A typed read answers only for the type the value was installed as.
//! - Weak maintenance runs once at the physical sweep boundary, after final marking.
//! - Strong handles in `IsolateData` name old-space cells only. Old space never moves, so
//!   these handles are visited as roots by every marking and by no scavenge.
//!   Ephemeral observations may name other cells when the value discards
//!   them at the preparation boundary.
//!
//! # See also
//! - [`crate::heap::GcHeap::install_isolate_data`]
//! - [`crate::heap::GcHeap::isolate_roots_mut`] for typed root storage.

#![forbid(unsafe_code)]

use std::any::Any;

use crate::compressed::RawGc;

/// One heap-owned collection of typed strong roots. Its layout belongs
/// to the embedder. Marking observes copies and nursery evacuation updates
/// the same cells in place. Report every handle exactly once per walk.
pub trait IsolateRoots: Any {
    /// Trace the current roots without allocating or reentering the heap.
    fn trace_roots(&self, trace: &mut crate::RootTrace<'_>);
}

/// Embedder state a [`crate::heap::GcHeap`] owns for its isolate.
pub trait IsolateData: Any {
    /// Report strong old-space handles by value. Marking never needs a
    /// writable address for these non-moving roots.
    fn visit_old_roots(&self, visitor: &mut dyn FnMut(RawGc));

    /// Discard ephemeral observations before collection can move or free
    /// their targets. The hook may not allocate, mark or reenter the mutator.
    fn prepare_collection(&self) {}

    /// Forget old-space weak entries after marking and before physical sweep.
    ///
    /// The hook must not allocate, mark, reenter the mutator or retain `heap`.
    /// It runs for full and split mark/sweep collections, independently of
    /// temporary extra-root registrations. Old-space handles never move.
    fn sweep_weak(&self, _heap: &crate::heap::GcHeap) {}
}

/// The heap's owned embedder value and the type it was installed as.
pub(crate) struct IsolateDataSlot {
    data: Box<dyn IsolateData>,
}

impl IsolateDataSlot {
    pub(crate) fn new<T: IsolateData>(data: T) -> Self {
        Self {
            data: Box::new(data),
        }
    }

    /// The value as `T`, when it was installed as `T`.
    #[inline]
    pub(crate) fn get<T: IsolateData>(&self) -> Option<&T> {
        (self.data.as_ref() as &dyn Any).downcast_ref()
    }

    /// [`Self::get`] for mutation.
    #[inline]
    pub(crate) fn get_mut<T: IsolateData>(&mut self) -> Option<&mut T> {
        (self.data.as_mut() as &mut dyn Any).downcast_mut()
    }

    pub(crate) fn prepare_collection(&self) {
        self.data.prepare_collection();
    }

    pub(crate) fn sweep_weak(&self, heap: &crate::heap::GcHeap) {
        self.data.sweep_weak(heap);
    }

    pub(crate) fn visit_old_roots(&self, visitor: &mut dyn FnMut(RawGc)) {
        self.data.visit_old_roots(visitor);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Counter(u32);

    impl IsolateData for Counter {
        fn visit_old_roots(&self, _visitor: &mut dyn FnMut(RawGc)) {}
    }

    struct Other;

    impl IsolateData for Other {
        fn visit_old_roots(&self, _visitor: &mut dyn FnMut(RawGc)) {}
    }

    #[test]
    fn typed_reads_answer_only_for_the_installed_type() {
        let mut slot = IsolateDataSlot::new(Counter(7));
        assert_eq!(slot.get::<Counter>().map(|counter| counter.0), Some(7));
        assert!(slot.get::<Other>().is_none());
        slot.get_mut::<Counter>().expect("installed type").0 = 9;
        assert_eq!(slot.get::<Counter>().map(|counter| counter.0), Some(9));
        assert!(slot.get_mut::<Other>().is_none());
    }
}
