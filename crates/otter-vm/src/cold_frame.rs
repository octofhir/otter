//! Cold side records for interpreter call frames.
//!
//! Each [`crate::Frame`] carries an `Option<ColdFrameIdx>` slot. When
//! an opcode needs cold protocol state (async parking,
//! pending ToPrimitive / bind / iterator ladder, etc.) it acquires a
//! slot from the per-interpreter [`ColdFramePool`] and writes through
//! it. Frames that never run a cold-state opcode (most short helpers,
//! arithmetic-only inner loops) never touch the pool.
//!
//! # Contents
//! - [`ColdFrame`] — the cold half of a call frame's bookkeeping.
//! - [`ColdFrameIdx`] — niche-encoded handle into the pool.
//! - [`ColdFramePool`] — Interpreter-owned slot + freelist storage.
//!
//! # Invariants
//! - `ColdFrameIdx` indexes `ColdFramePool::slots` as `idx.get() - 1`.
//! - A cold read guard must end before a safepoint. The collector borrows
//!   the live records exclusively while forwarding their fields.
//! - Released slots are reset to [`ColdFrame::default`] so a freshly
//!   acquired slot never observes a previous frame's state.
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

use otter_gc::raw::SlotVisitor;

use crate::frame_state::{
    AsyncFrameState, PendingBindFunction, PendingGetIterator, PendingIteratorNext,
    PendingToPrimitive,
};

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
/// (`async_state` / `generator_owner`) lives here with the rest of the uncommon
/// control-flow state instead of inflating every hot [`crate::Frame`].
#[derive(Debug, Default, Clone)]
pub struct ColdFrame {
    /// Whether the pool currently hands this slot to a frame.
    ///
    /// Released slots reset to `Default`, so tracing one visits nothing — but
    /// proving that costs a walk of every field, and the collector pays it for
    /// the whole pool on every collection. One flag turns that into a branch.
    acquired: bool,
    /// Loop header that initiated the current native OSR entry. Consumed on
    /// compiled completion before interpreter execution resumes.
    pub osr_origin: Option<u32>,
    /// This optimized poll charged a yield. Rotate once the interpreter owns
    /// the reconstructed registers, before executing the loop header.
    pub(crate) yield_on_optimized_exit: bool,
    /// Complete-path evidence for this physical activation in the current
    /// function retraining generation. Recursion owns independent records.
    pub(crate) tier_retraining: Option<crate::tier_policy::RetrainingActivation>,
    /// Result promise owned by a regular async-function invocation. Return and
    /// uncaught-throw paths settle it instead of writing into a caller window.
    pub async_state: Option<AsyncFrameState>,
    /// Generator object whose currently active or parked body owns this frame.
    /// Yield/start/async-generator await paths use the backlink to transfer the
    /// frame back into the generator body.
    pub generator_owner: Option<crate::generator::JsGenerator>,
    /// State machine for the in-flight ECMA-262 §7.1.1 `ToPrimitive`
    /// ladder. See [`crate::frame_state::PendingToPrimitive`].
    pub pending_to_primitive: Option<PendingToPrimitive>,
    /// In-flight ECMA-262 §20.2.3.2 `Function.prototype.bind` metadata
    /// collection.
    pub pending_bind_function: Option<PendingBindFunction>,
    /// In-flight ECMA-262 §7.4.3 `GetIterator` over a user object.
    pub pending_get_iterator: Option<PendingGetIterator>,
    /// In-flight ECMA-262 §7.4.5 `IteratorNext` over a user iterator.
    pub pending_iterator_next: Option<PendingIteratorNext>,
}

impl ColdFrame {
    pub(crate) fn visit_function_ids(&self, visitor: &mut dyn FnMut(u32)) {
        if let Some(pending) = &self.pending_to_primitive {
            crate::code_liveness::visit_value(&pending.obj, visitor);
        }
        if let Some(pending) = &self.pending_bind_function {
            crate::code_liveness::visit_value(&pending.target, visitor);
            crate::code_liveness::visit_value(&pending.bound_this, visitor);
            for value in &pending.bound_args {
                crate::code_liveness::visit_value(value, visitor);
            }
            if let Some(value) = &pending.target_length {
                crate::code_liveness::visit_value(value, visitor);
            }
        }
        if let Some(pending) = &self.pending_iterator_next {
            crate::code_liveness::visit_value(&pending.iterator, visitor);
        }
    }

    /// Whether this slot is logically empty (no cold state worth
    /// keeping).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.tier_retraining.is_none()
            && self.async_state.is_none()
            && self.generator_owner.is_none()
            && self.pending_to_primitive.is_none()
            && self.pending_bind_function.is_none()
            && self.pending_get_iterator.is_none()
            && self.pending_iterator_next.is_none()
    }

    /// Trace GC slots reachable through cold protocol state.
    ///
    /// `crate::Frame::trace_frame_slots` traces hot fields; the
    /// caller must additionally trace this record for any frame whose
    /// `cold` slot is `Some`.
    pub(crate) fn trace_cold_slots(
        &mut self,
        visitor: &mut (impl crate::frame_state::FrameEdges + ?Sized),
    ) {
        if let Some(async_state) = &mut self.async_state {
            visitor.handle(async_state.result_promise.body_handle_mut());
        }
        if let Some(owner) = &mut self.generator_owner {
            visitor.handle(owner.body_handle_mut());
        }
        if let Some(p) = &mut self.pending_to_primitive {
            visitor.value(&mut p.obj);
        }
        if let Some(p) = &mut self.pending_bind_function {
            visitor.value(&mut p.target);
            visitor.value(&mut p.bound_this);
            for arg in &mut p.bound_args {
                visitor.value(arg);
            }
            if let Some(name) = &mut p.target_length {
                visitor.value(name);
            }
        }
        if let Some(p) = &mut self.pending_iterator_next {
            visitor.value(&mut p.iterator);
        }
        // `pending_get_iterator` carries only pc + dst, no values.
    }
}

/// Per-interpreter pool of cold frame records.
///
/// Growth is monotonic; the freelist makes reuse O(1). Typical peak
/// occupancy is on the order of the live frame stack depth (dozens),
/// so the backing `Vec<ColdFrame>` stays small.
#[derive(Debug, Default)]
pub struct ColdFramePool {
    slots: RefCell<Vec<ColdFrame>>,
    free: Vec<u32>,
}

impl ColdFramePool {
    /// Construct an empty pool. Equivalent to [`Self::default`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Drop every pool slot. Called when the interpreter is reset
    /// between top-level runs.
    pub fn clear(&mut self) {
        self.slots.get_mut().clear();
        self.free.clear();
    }

    /// Acquire a fresh, zeroed slot and return its handle.
    pub fn acquire(&mut self) -> ColdFrameIdx {
        if let Some(slot) = self.free.pop() {
            // Slot was reset on release; only the acquired flag is restored.
            self.slots.get_mut()[slot as usize].acquired = true;
            return ColdFrameIdx::from_slot(slot);
        }
        let slot = u32::try_from(self.slots.get_mut().len()).expect("cold-frame pool fits in u32");
        self.slots.get_mut().push(ColdFrame {
            acquired: true,
            ..ColdFrame::default()
        });
        ColdFrameIdx::from_slot(slot)
    }

    /// Hand a slot back to the freelist. Resets the slot so future
    /// callers never observe leftover state.
    pub fn release(&mut self, idx: ColdFrameIdx) {
        let slot = idx.slot();
        self.slots.get_mut()[slot] = ColdFrame::default();
        self.free.push(slot as u32);
    }

    /// Detach an owned cold record from the pool. Used when a frame is
    /// parked off the dispatcher stack (async await, generator yield)
    /// and must carry its cold state on a heap-owned continuation.
    pub fn detach(&mut self, idx: ColdFrameIdx) -> ColdFrame {
        let slot = idx.slot();
        let owned = std::mem::take(&mut self.slots.get_mut()[slot]);
        self.free.push(slot as u32);
        owned
    }

    /// Re-attach an owned cold record into the pool. Used on
    /// async/generator resume to restore the parked cold state.
    pub fn attach(&mut self, cold: ColdFrame) -> ColdFrameIdx {
        let idx = self.acquire();
        self.slots.get_mut()[idx.slot()] = cold;
        // The re-attached record travels without pool bookkeeping.
        self.slots.get_mut()[idx.slot()].acquired = true;
        idx
    }

    /// Borrow a slot. `None` is not possible for valid `idx`; the
    /// option shape is for caller ergonomics with `Option<ColdFrameIdx>`.
    #[inline]
    #[must_use]
    pub fn get(&self, idx: ColdFrameIdx) -> Ref<'_, ColdFrame> {
        Ref::map(self.slots.borrow(), |slots| &slots[idx.slot()])
    }

    /// Mutable borrow of a slot.
    #[inline]
    #[must_use]
    pub fn get_mut(&mut self, idx: ColdFrameIdx) -> &mut ColdFrame {
        &mut self.slots.get_mut()[idx.slot()]
    }

    /// Number of live (acquired but not released) slots.
    #[must_use]
    pub fn live_len(&self) -> usize {
        self.slots.borrow().len() - self.free.len()
    }

    /// Trace every pool slot. Released slots are reset to the empty
    /// default on release, so tracing them is a no-op; acquired slots are
    /// traced whether or not a stacked frame references them yet. This is
    /// what keeps a cold record filled during frame construction — before
    /// the frame is pushed onto any traced stack — alive and forwarded
    /// across a collection.
    pub fn trace_all(&self, visitor: &mut SlotVisitor<'_>) {
        for slot in self.slots.borrow_mut().iter_mut() {
            if slot.acquired {
                slot.trace_cold_slots(visitor);
            }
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
}
