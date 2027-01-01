//! Cold side records for interpreter call frames.
//!
//! Each [`crate::Frame`] carries an `Option<ColdFrameIdx>` slot. When
//! an opcode needs cold protocol state (async parking,
//! pending ToPrimitive / iterator ladder, etc.) it acquires a
//! slot from the per-interpreter [`ColdFramePool`] and writes through
//! it. Frames that never run a cold-state opcode (most short helpers,
//! arithmetic-only inner loops) never touch the pool.
//!
//! # Contents
//! - [`ColdFrame`] — the cold half of a call frame's bookkeeping.
//! - [`ColdFrameIdx`] — niche-encoded handle into the pool.
//! - [`ColdFramePool`] — heap-owned stack with reusable interior holes.
//!
//! # Invariants
//! - `ColdFrameIdx` indexes `ColdFramePool::slots` as `idx.get() - 1`.
//! - A cold read guard must end before a safepoint. The collector borrows
//!   the live records exclusively while forwarding their fields.
//! - A slot owns its occupancy independently of its record. Moving or
//!   replacing a record cannot change whether the collector visits it.
//! - Removing the top slot never grows the free list. Interior holes
//!   preserve the indices of all surviving frames.
//! - Frames parked off the dispatcher stack (async await / generator
//!   yield) **must** detach their cold record (see
//!   [`ColdFramePool::detach`]) before being stored on a heap-owned
//!   continuation, then re-attach via [`ColdFramePool::attach`] on
//!   resume. Pool indices are not stable across detach/attach.
//!
//! # See also
//! - [`crate::frame_state`]

#![forbid(unsafe_code)]

use std::cell::{Ref, RefCell};
use std::num::NonZeroU32;

use crate::frame_state::{PendingProtocol, SuspensionOwner};

/// Niche-encoded handle into a [`ColdFramePool`]. Stored as
/// `Option<ColdFrameIdx>` (4 bytes) on the hot frame; `None` means no
/// cold record has been acquired yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(transparent)]
pub struct ColdFrameIdx(NonZeroU32);

impl ColdFrameIdx {
    /// Index into `ColdFramePool::slots` (zero-based).
    #[inline]
    #[must_use]
    pub fn slot(self) -> usize {
        self.0.get() as usize - 1
    }

    #[inline]
    fn from_slot(slot: u32) -> Self {
        // Slot indices originate from `slots.len()` (already < u32::MAX
        // for any practical pool) — `slot + 1` cannot wrap.
        Self(NonZeroU32::new(slot + 1).expect("pool slot fits in u32"))
    }
}

/// Cold half of a call frame. Pool-allocated and shared via
/// [`ColdFrameIdx`].
///
/// Ordinary synchronous frames allocate this record only for uncommon work,
/// including interpreted retraining after deopt. Suspension ownership
/// (`SuspensionOwner`) lives here with the rest of the uncommon
/// control-flow state instead of inflating every hot [`crate::Frame`].
#[derive(Debug, Default, Clone)]
pub struct ColdFrame {
    /// Loop header that initiated the current native OSR entry. Consumed on
    /// compiled completion before interpreter execution resumes.
    pub osr_origin: Option<u32>,
    /// This optimized poll charged a yield. Rotate once the interpreter owns
    /// the reconstructed registers, before executing the loop header.
    pub(crate) yield_on_optimized_exit: bool,
    /// Complete-path evidence for this physical activation in the current
    /// function retraining generation. Recursion owns independent records.
    pub(crate) tier_retraining: Option<crate::tier_policy::RetrainingActivation>,
    /// Preserved through parking and transferred back on resume.
    pub(crate) suspension: Option<SuspensionOwner>,
    /// A child return consumes this before the next bytecode fetch.
    pub(crate) protocol: Option<PendingProtocol>,
}

impl otter_gc::GcStore for ColdFrame {
    fn visit_gc_edges(&self, visit: &mut (impl FnMut(otter_gc::GcEdge) + ?Sized)) {
        match &self.suspension {
            Some(SuspensionOwner::Async(promise)) => promise.body_handle().visit_gc_edges(visit),
            Some(SuspensionOwner::Generator(owner)) => owner.visit_gc_edges(visit),
            None => {}
        }
        if let Some(value) = self.protocol_value() {
            value.visit_gc_edges(visit);
        }
    }
}

impl ColdFrame {
    fn protocol_value(&self) -> Option<&crate::Value> {
        match &self.protocol {
            Some(
                PendingProtocol::ToPrimitive { obj: value, .. }
                | PendingProtocol::IteratorNext {
                    iterator: value, ..
                },
            ) => Some(value),
            Some(PendingProtocol::GetIterator { .. }) | None => None,
        }
    }

    pub(crate) fn visit_function_ids(&self, visitor: &mut dyn FnMut(u32)) {
        if let Some(value) = self.protocol_value() {
            crate::code_liveness::visit_value(value, visitor);
        }
    }

    /// Whether this slot is logically empty (no cold state worth
    /// keeping).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.tier_retraining.is_none() && self.suspension.is_none() && self.protocol.is_none()
    }

    /// Trace GC slots reachable through cold protocol state.
    ///
    /// `crate::Frame::trace_fields` traces hot fields; the
    /// caller must additionally trace this record for any frame whose
    /// `cold` slot is `Some`.
    pub(crate) fn trace_cold_slots(
        &mut self,
        visitor: &mut (impl crate::frame_state::FrameEdges + ?Sized),
    ) {
        match &mut self.suspension {
            Some(SuspensionOwner::Async(promise)) => visitor.handle(promise.body_handle_mut()),
            Some(SuspensionOwner::Generator(owner)) => visitor.handle(owner.body_handle_mut()),
            None => {}
        }
        if let Some(
            PendingProtocol::ToPrimitive { obj: value, .. }
            | PendingProtocol::IteratorNext {
                iterator: value, ..
            },
        ) = &mut self.protocol
        {
            visitor.value(value);
        }
    }
}

/// Heap-owned pool of cold frame records.
///
/// Ordinary returns pop the stack. Only out-of-order releases need a
/// reusable hole, so the common path never allocates a second buffer.
#[derive(Debug, Default)]
pub struct ColdFramePool {
    slots: RefCell<Vec<Option<ColdFrame>>>,
    free: Vec<u32>,
}

impl ColdFramePool {
    // Keep ordinary recursive calls allocation-free after warmup. A burst
    // of deep recursion must not retain a large vector in an idle heap.
    const RETAINED_SLOTS: usize = (64 * 1024) / size_of::<Option<ColdFrame>>();

    /// Construct an empty pool. Equivalent to [`Self::default`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Drop every pool slot. Called when the interpreter is reset
    /// between top-level runs.
    pub fn clear(&mut self) {
        let slots = self.slots.get_mut();
        if slots.capacity() > Self::RETAINED_SLOTS {
            *slots = Vec::new();
        } else {
            slots.clear();
        }
        if self.free.capacity() > Self::RETAINED_SLOTS {
            self.free = Vec::new();
        } else {
            self.free.clear();
        }
    }

    /// Acquire a fresh, zeroed slot and return its handle.
    pub fn acquire(&mut self) -> ColdFrameIdx {
        self.attach(ColdFrame::default())
    }

    /// Drop the record and make the slot available for reuse.
    pub fn release(&mut self, idx: ColdFrameIdx) {
        drop(self.detach(idx));
    }

    /// Detach an owned cold record from the pool. Used when a frame is
    /// parked off the dispatcher stack (async await, generator yield)
    /// and must carry its cold state on a heap-owned continuation.
    #[inline]
    pub fn detach(&mut self, idx: ColdFrameIdx) -> ColdFrame {
        let slot = idx.slot();
        let slots = self.slots.get_mut();
        let owned = slots[slot].take().expect("live cold frame");
        if slot + 1 == slots.len() {
            slots.pop();
        } else {
            self.free.push(slot as u32);
        }
        if slots.len() == self.free.len() {
            self.clear();
        }
        owned
    }

    /// Re-attach an owned cold record into the pool. Used on
    /// async/generator resume to restore the parked cold state.
    pub fn attach(&mut self, cold: ColdFrame) -> ColdFrameIdx {
        let slots = self.slots.get_mut();
        if let Some(slot) = self.free.pop() {
            let hole = &mut slots[slot as usize];
            debug_assert!(hole.is_none());
            *hole = Some(cold);
            return ColdFrameIdx::from_slot(slot);
        }
        let idx = ColdFrameIdx::from_slot(
            u32::try_from(slots.len()).expect("cold-frame pool fits in u32"),
        );
        slots.push(Some(cold));
        idx
    }

    /// Borrow a slot. `None` is not possible for valid `idx`; the
    /// option shape is for caller ergonomics with `Option<ColdFrameIdx>`.
    #[inline]
    #[must_use]
    pub fn get(&self, idx: ColdFrameIdx) -> Ref<'_, ColdFrame> {
        Ref::map(self.slots.borrow(), |slots| {
            slots[idx.slot()].as_ref().expect("live cold frame")
        })
    }

    /// Mutable borrow of a slot.
    #[inline]
    #[must_use]
    pub fn get_mut(&mut self, idx: ColdFrameIdx) -> &mut ColdFrame {
        self.slots.get_mut()[idx.slot()]
            .as_mut()
            .expect("live cold frame")
    }

    /// Number of live (acquired but not released) slots.
    #[must_use]
    pub fn live_len(&self) -> usize {
        self.slots.borrow().len() - self.free.len()
    }

    /// Include live records under construction before their hot frames
    /// have been published. Popped frames are outside the scan entirely.
    pub(crate) fn trace_roots(&self, visitor: &mut otter_gc::RootTrace<'_>) {
        for slot in self.slots.borrow_mut().iter_mut().flatten() {
            slot.trace_cold_slots(visitor);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acquire_release_round_trip() {
        let mut pool = ColdFramePool::new();
        let a = pool.acquire();
        let b = pool.acquire();
        assert_ne!(a, b);
        assert_eq!(pool.live_len(), 2);
        pool.release(a);
        assert_eq!(pool.live_len(), 1);
        let c = pool.acquire();
        // Freelist reuse: c should reclaim a's slot.
        assert_eq!(c, a);
        pool.release(b);
        pool.release(c);
        assert_eq!(pool.live_len(), 0);
    }

    #[test]
    fn idx_size_is_four() {
        // Hot frame depends on this niche encoding for its size goal.
        assert_eq!(
            std::mem::size_of::<Option<ColdFrameIdx>>(),
            std::mem::size_of::<u32>(),
        );
    }

    #[test]
    fn detach_attach_round_trip() {
        let mut pool = ColdFramePool::new();
        let a = pool.acquire();
        let cold = pool.detach(a);
        assert!(cold.is_empty());
        // Detach freed the slot; next acquire reuses it.
        let b = pool.acquire();
        assert_eq!(a, b);
        let _re = pool.attach(cold);
    }

    #[test]
    fn returns_pop_without_allocating_a_free_list_and_release_peak_storage() {
        let mut pool = ColdFramePool::new();
        let outer = pool.acquire();
        let nested: Vec<_> = (0..ColdFramePool::RETAINED_SLOTS)
            .map(|_| pool.acquire())
            .collect();
        for idx in nested.into_iter().rev() {
            pool.release(idx);
        }
        assert_eq!(pool.slots.get_mut().len(), 1);
        assert_eq!(pool.free.capacity(), 0);
        pool.release(outer);
        assert_eq!(pool.slots.get_mut().capacity(), 0);
    }

    #[test]
    fn mixed_detach_and_return_preserve_other_indices_and_forget_holes_at_idle() {
        let mut pool = ColdFramePool::new();
        let [a, b, c, d] = std::array::from_fn(|_| pool.acquire());
        pool.get_mut(b).osr_origin = Some(23);
        pool.get_mut(c).osr_origin = Some(41);
        let saved = pool.detach(b);
        pool.release(d);
        assert_eq!(pool.get(c).osr_origin, Some(41));
        let reused = pool.acquire();
        assert_eq!(reused, b);
        assert_eq!(pool.get(reused).osr_origin, None);
        pool.release(a);
        pool.release(reused);
        pool.release(c);
        assert!(pool.free.is_empty());
        assert!(pool.slots.get_mut().is_empty());
        let resumed = pool.attach(saved);
        assert_eq!(pool.get(resumed).osr_origin, Some(23));
    }
}
