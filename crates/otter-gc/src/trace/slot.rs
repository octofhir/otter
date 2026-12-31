//! Typed relocation of stopped strong fields.
//!
//! # Contents
//! - [RelocationSlot] reports the real storage address and lends one offset.
//! - [BodyTracer] updates exclusive fields and returns tagged offsets to the VM.
//! - [crate::SharedHandle] owns atomics for slots shared across body visits.
//!
//! # Invariants
//! - Roots are visited before helper dispatch and ephemerons after join.
//!   Workers claim distinct bodies. The shared suffix layout lock serializes
//!   visits through the slab and through its owner before either loads a word.
//! - Marking and inspection leave the field untouched. Relocation commits
//!   before the next visit, including a repeat visit through an alias.
//! - Addresses identify storage for coverage and diagnostics only. A visitor
//!   cannot use the field address to write through a different Rust type.
//!
//! # See also
//! - [super::BodyTracer] selects the collector operation.

#![forbid(unsafe_code)]

use super::{BodyTracer, RawGc};
use std::cell::Cell;

/// A temporary offset and its physical owner's address for this visit.
/// Only the owner can encode the updated offset into its representation.
pub(crate) struct RelocationSlot<'a> {
    offset: &'a Cell<RawGc>,
    address: usize,
}

impl<'a> RelocationSlot<'a> {
    #[inline]
    pub(crate) fn compressed(cell: &'a Cell<RawGc>) -> Self {
        Self {
            offset: cell,
            address: cell.as_ptr().addr(),
        }
    }

    #[inline]
    pub(crate) fn address(&self) -> usize {
        self.address
    }

    #[inline]
    pub(crate) fn load(&self) -> RawGc {
        self.offset.get()
    }

    #[inline]
    pub(crate) fn relocate(self, target: RawGc) {
        self.offset.set(target);
    }
}

impl BodyTracer<'_> {
    /// Visit the actual compressed field, preserving its payload type.
    #[inline]
    pub fn handle<T: ?Sized>(&mut self, field: &mut crate::Gc<T>) {
        if !field.is_null() {
            self.nullable_slot(field);
        }
    }

    /// Include null slots when auditing the location of all storage words.
    #[inline]
    pub(crate) fn nullable_slot<T: ?Sized>(&mut self, field: &mut crate::Gc<T>) {
        field.trace_slot(self);
    }

    /// A private handle lends its actual field directly to the collector.
    #[inline]
    pub(crate) fn exclusive_offset(&mut self, raw: &mut RawGc) {
        let slot = Cell::from_mut(raw);
        self.visit::<false>(slot.get(), || RelocationSlot::compressed(slot));
    }

    /// The registered layout has already selected a compressed handle.
    #[inline]
    pub(super) fn compressed_word(&mut self, word: &mut u32) {
        if *word != 0 {
            let (_, after) =
                self.visit_offset::<false>(std::ptr::from_ref(word).addr(), RawGc(*word));
            if *word != after.offset() {
                *word = after.offset();
            }
        }
    }

    /// Shared fields use atomic loads and stores even for repeated visits
    /// through distinct remembered parents.
    #[inline]
    pub fn handle_shared<T: ?Sized>(&mut self, slot: &crate::SharedHandle<T>) {
        slot.trace(self);
    }

    /// Return the dirty-range decision and classified edge's current offset.
    /// The cell supplies only its address for auditing. The VM owns the
    /// complete tagged word and commits the result under its original borrow.
    #[must_use]
    #[inline]
    pub fn tagged_word<T, const ARRAY: bool>(
        &mut self,
        cell: &Cell<T>,
        handle: crate::Gc<()>,
    ) -> (bool, u32) {
        let (dirty, after) = self.visit_offset::<ARRAY>(cell.as_ptr().addr(), handle.raw());
        (dirty, after.offset())
    }

    /// The temporary belongs to one synchronous visit. The original
    /// address remains visible to the verifier even for a null field.
    #[inline(always)]
    pub(crate) fn visit_offset<const ARRAY: bool>(
        &mut self,
        address: usize,
        edge: RawGc,
    ) -> (bool, RawGc) {
        let offset = Cell::new(edge);
        let dirty = self.visit::<ARRAY>(edge, || RelocationSlot {
            offset: &offset,
            address,
        });
        (dirty, offset.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_tagged_visits_commit_before_reloading_the_field() {
        let prefix = 0x1000_0000_0000u64;
        let cell = Cell::new(prefix | 8);
        let mut visits = 0;
        let mut forward = |slot: RelocationSlot<'_>| {
            assert_eq!(slot.address(), cell.as_ptr().addr());
            assert_eq!(slot.load().offset(), cell.get() as u32);
            if visits == 0 {
                slot.relocate(RawGc(16));
            }
            visits += 1;
            true
        };
        let mut trace = BodyTracer::evacuation(&mut forward);
        let (dirty, offset) = trace.tagged_word::<_, true>(&cell, RawGc(8).erase());
        assert!(dirty);
        assert_eq!(cell.get(), prefix | 8);
        cell.set(prefix | u64::from(offset));
        assert_eq!(
            trace.tagged_word::<_, true>(&cell, RawGc(16).erase()),
            (true, 16)
        );
        assert_eq!(visits, 2);
    }

    #[test]
    fn pending_handle_relocation_visits_the_owners_actual_word() {
        let handle = crate::SharedHandle::new(RawGc(8).erase());
        let address = std::ptr::from_ref(&handle).addr();
        super::super::body_tracer(&mut |slot| {
            assert_eq!(slot.address(), address);
            assert_eq!(slot.load().offset(), 8);
            slot.relocate(RawGc(16));
        })
        .handle_shared(&handle);
        assert_eq!(handle.get().offset(), 16);
    }
}
