//! Write barriers for the page heap.
//!
//! Every heap pointer store goes through a barrier. Two duties
//! stack on the same call site:
//!
//! 1. **Generational barrier** (load-bearing) — when an old-gen
//!    object is updated to point at a young-gen object, record the
//!    parent in the per-isolate remembered set (the object-granular
//!    store buffer, deduped by `GcHeader` `FLAG_REMEMBERED`). The
//!    scavenger re-traces every remembered parent and evacuates its
//!    young children even when no other root references them.
//! 2. **Insertion (Dijkstra) barrier** — while a marking cycle is
//!    active, shading every white old child gray on insertion preserves
//!    the strong tri-color invariant against the concurrent marker. Young
//!    children are left alone: the cycle never marks young cells.
//!
//! # Contents
//!
//! - [WriteBarrier::publish] decodes a single word before reading barrier
//!   flags. An immediate word has no insertion or remembering obligation.
//! - Aggregates, initialized objects and bulk fills bind one parent
//!   and one marking phase for the whole traversal.
//!   A birth borrows the installed header directly, disjoint from the payload.
//!   Birth traces can request per-range age even for a remembered parent.
//!
//! # Invariants
//!
//! - No safepoint occurs while a store is recording its edges. The
//!   parent generation and the marking phase are stable throughout.
//! - The remembered entry is the **parent object**, never the
//!   mutated slot. Traced slots routinely live outside the
//!   parent's cell (boxed frames, `VecDeque` buffers, spilled
//!   `SmallVec` storage are malloc-owned); there is no in-cage slot
//!   address to record. The scavenger re-traces each parent's young
//!   edges through its current body. The default trace visits every
//!   slot; bodies with complete mutation bookkeeping may restrict
//!   it to dirty ranges. Dedup via `FLAG_REMEMBERED` keeps the buffer bounded
//!   by the number of distinct mutated old parents, not write count.
//! - Runtime and generated stores share the
//!   remembered-parent insertion boundary.
//!
//! # See also
//! - [`crate::GcHeap::record_write`] and [`crate::GcHeap::record_bulk_writes`].

#![forbid(unsafe_code)]

use crate::compressed::RawGc;
use crate::header::GcHeader;
use crate::marking::MarkingState;
use crate::store::{GcEdge, GcStore};

/// A store has two independent obligations. Remembering the parent can
/// finish on the first young edge. Marking must see every remaining edge.
pub(crate) struct WriteBarrier<'a> {
    remembered: &'a mut Vec<RawGc>,
    pending: Option<&'a GcHeader>,
    marking: Option<&'a mut MarkingState>,
}

impl<'a> WriteBarrier<'a> {
    /// Entry for typed stores, including stores under a write pin. Do not
    /// inspect the parent for immediate words. For a compound store, bind
    /// the barrier once, skipping enumeration entirely when inactive.
    #[inline]
    pub(crate) fn publish<V: GcStore + ?Sized>(
        parent: &GcHeader,
        marking: &mut MarkingState,
        remembered: &mut Vec<RawGc>,
        value: &V,
    ) {
        if V::SINGLE_SLOT {
            value.visit_gc_edges(&mut |edge| {
                WriteBarrier::new(parent, marking, remembered).record(edge);
            });
        } else {
            WriteBarrier::new(parent, marking, remembered).record_store(value);
        }
    }

    #[inline]
    pub(crate) fn new(
        parent: &'a GcHeader,
        marking: &'a mut MarkingState,
        remembered: &'a mut Vec<RawGc>,
    ) -> Self {
        Self {
            remembered,
            pending: parent.needs_remembering().then_some(parent),
            marking: marking.is_marking().then_some(marking),
        }
    }

    #[inline]
    pub(crate) fn active(&self) -> bool {
        self.pending.is_some() || self.marking.is_some()
    }

    #[inline]
    pub(crate) fn record_store(&mut self, value: &(impl GcStore + ?Sized)) {
        if self.active() {
            value.visit_gc_edges(&mut |edge| self.record(edge));
        }
    }

    #[inline]
    pub(crate) fn record(&mut self, edge: GcEdge) {
        self.record_edge(edge, false);
    }

    /// Range bookkeeping needs the child's generation even after the
    /// first young edge has remembered the parent. Marking still runs once.
    #[inline]
    pub(crate) fn record_edge(&mut self, edge: GcEdge, track: bool) -> bool {
        if !track && !self.active() {
            return false;
        }
        let young = edge.mark_store(self.marking.as_deref_mut(), track || self.pending.is_some());
        if young && let Some(parent) = self.pending.take() {
            parent.set_remembered();
            // The cage is 4 GiB aligned. Only the low word enters the
            // remembered set. No address is used to recover a reference.
            self.remembered
                .push(RawGc(std::ptr::from_ref(parent).addr() as u32));
        }
        young
    }
}
