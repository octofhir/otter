//! Bind physical page storage to the borrow that authorizes each view.
//!
//! # Contents
//! - Cell pins select only their own headers. [Tail] carries a bounded suffix.
//! - [Vacancy] lends fresh bytes before installation.
//! - [transfer] takes complete array records or a fixed owner and variable bank.
//! - [Fixed] accounts for prefix padding before a typed scalar suffix.
//! - [Bank] keeps variable loans disjoint without a synthetic DST pointer.
//! - [pin] selects a physical target. [Grant] binds it without changing its lifetime.
//!
//! # Invariants
//! The mapping supplies provenance. Never widen a reference to a field into
//! its containing allocation. Live suffix views may alias disjoint writes,
//! so only vacant memory permits a mutable byte view of the full range.
//!
//! # See also
//! [super::owner] owns the transitions into and out of installed storage.

use super::super::{SnapshotWord, TraceBody};
use super::{GcHeader, HEADER_SIZE, MaybeUninit, SafeTraceable};
use crate::header::FREE_TAG;
use crate::heap::TailSlot;
use crate::page::HeaderPin;
use crate::page::{Bank, CELL_SIZE, Prefix, Storage, Vacancy};
use crate::trace::snapshot::AtomicField;

mod pin;
mod transfer;
pub(in crate::trace::cell::projection) use pin::Tail;
use pin::{Shared, Unique};

enum Grant<'a, T: ?Sized> {
    Shared(Shared<'a, T>),
    Exclusive(Unique<'a, T>),
}

enum View<'a, T: ?Sized> {
    Shared(&'a T),
    Exclusive(&'a mut T),
}

impl<'a, T: ?Sized> Grant<'a, T> {
    #[inline(always)]
    #[expect(unsafe_code, reason = "bind the final typed grant to its page borrow")]
    fn bind(self) -> View<'a, T> {
        // SAFETY: only the projection module issues these grants. Each pin
        // covers its entire aligned target for 'a. Shared access selects
        // initialized fields, atomic words or opaque MaybeUninit storage.
        // A unique grant owns one disjoint field, a tail or a complete cell.
        // Fresh prefixes use MaybeUninit until installed. Retirement writes
        // the valid discriminant before binding the disposal representation.
        unsafe {
            match self {
                Self::Shared(span) => View::Shared(span.into_ptr().as_ref()),
                Self::Exclusive(slot) => View::Exclusive(slot.into_ptr().as_mut()),
            }
        }
    }
}

impl<'a, T: ?Sized> Shared<'a, T> {
    #[inline(always)]
    fn read(self) -> &'a T {
        let View::Shared(value) = Grant::Shared(self).bind() else {
            unreachable!()
        };
        value
    }
}

impl<'a, T: ?Sized> Unique<'a, T> {
    #[inline(always)]
    fn project(self) -> &'a mut T {
        let View::Exclusive(value) = Grant::Exclusive(self).bind() else {
            unreachable!()
        };
        value
    }
}

impl<'pin> HeaderPin<'pin> {
    #[inline(always)]
    pub(crate) fn header(self) -> &'pin GcHeader {
        Shared::header(self).read()
    }
}

impl<'pin> TraceBody<'pin> {
    /// Only a disjoint payload edit may retain the header across the edit.
    #[inline(always)]
    pub(in crate::trace::cell) fn pinned_header(&self) -> &'pin GcHeader {
        self.header_pin().header()
    }
}

impl<'pin, T> Tail<'pin, T> {
    #[inline(always)]
    pub(in crate::trace::cell::projection) fn prefix<W>(&self, count: usize) -> &'pin [W] {
        self.sequence(count).read()
    }

    /// Do not borrow a whole bank when a writer may own other slots.
    #[inline(always)]
    pub(in crate::trace::cell::projection) fn slot<W>(&self, index: usize) -> &'pin W {
        self.element(index).read()
    }
}

impl<'a, T: SafeTraceable, W: SnapshotWord> AtomicField<'a, T, W> {
    #[inline(always)]
    pub(in crate::trace) fn project(self) -> &'a W::Atomic {
        Shared::atomic(self).read()
    }
}

impl<'pin> TraceBody<'pin> {
    #[inline(always)]
    pub(in crate::trace::cell::projection) fn read_typed<T: SafeTraceable>(&self) -> &'pin T {
        debug_assert_eq!(self.header().type_tag(), T::TYPE_TAG);
        // The checked downcast or GcRef certifies T for the pin.
        Shared::fixed(self).read()
    }
}

/// The cell header can increase the fixed prefix's alignment. Match its
/// trailing padding without including the concurrently accessed header.
#[repr(C, align(4))]
struct Fixed<T>(T);

impl TraceBody<'_> {
    #[inline(always)]
    pub(super) fn edit_fixed<T: SafeTraceable>(&mut self) -> &mut T {
        Unique::fixed(self).project()
    }

    /// A verified writer borrows only its appended bytes. The preceding
    /// bytes may remain shared by a reader.
    #[inline(always)]
    pub(super) fn append_bytes<T: SafeTraceable>(&mut self, start: usize, bytes: &[u8]) {
        if !bytes.is_empty() {
            Unique::append::<T>(self, start, bytes.len())
                .project()
                .write_copy_of_slice(bytes);
        }
    }

    /// Only an admitted LAB extension can initialize the new suffix.
    /// No integer reference covers these bytes until the fill completes.
    pub(super) fn zero_extension<T: crate::heap::DensePayload>(
        &mut self,
        start: usize,
        end: usize,
    ) {
        assert!(end > start);
        Unique::append::<T>(self, start, end - start)
            .project()
            .fill(MaybeUninit::new(0));
    }

    /// The owner checked the initialized count. Neither loan covers the header.
    #[inline(always)]
    pub(super) fn units<T: SafeTraceable, W: crate::heap::InlineWord>(
        &mut self,
        bytes: usize,
        count: usize,
    ) -> (&mut T, &mut [W]) {
        let storage = Unique::units::<T, W>(self, bytes, count).project();
        (&mut storage.fixed.0, storage.tail)
    }

    #[inline(always)]
    pub(super) fn restore_slot<T, F>(
        &mut self,
        field: crate::GcField<T, F>,
    ) -> &mut MaybeUninit<F> {
        Unique::restore(self, field).project()
    }

    #[inline(always)]
    pub(super) fn trim_window<T: crate::heap::DensePayload>(
        &mut self,
    ) -> Bank<'_, GcHeader, MaybeUninit<u64>> {
        Unique::trim::<T>(self).project()
    }
}

// Primitive enum representation fixes each variant as a C struct beginning
// with its u8 discriminant. Both variants have seven more header bytes.
// This discriminant is private to disposal, independent of live type tags.
const OWNED: u8 = FREE_TAG - 1;
#[repr(u8)]
#[allow(dead_code)] // Occupied is projected from an initialized cell.
enum Disposal<T> {
    Occupied([u8; HEADER_SIZE - 1], T) = OWNED,
    Filler([u8; HEADER_SIZE - 1]) = FREE_TAG,
}

// Keep the variant temporary off the successful allocation path.
#[cfg_attr(debug_assertions, inline(never))]
#[cfg_attr(not(debug_assertions), inline(always))]
pub(super) fn dispose<T>(slot: &mut Prefix<T>, bytes: u32) {
    let [a, b, c, d] = bytes.to_ne_bytes();
    *Unique::withdraw(slot, bytes).project() = Disposal::Filler([0, 0, 0, a, b, c, d]);
}

impl<'a> Vacancy<'a> {
    pub(crate) fn records<R>(self) -> &'a mut [MaybeUninit<R>] {
        Unique::vacancy(self).records().project()
    }

    /// Only a consumed reservation can lend a mutable byte slice.
    #[inline(always)]
    pub(crate) fn bytes(self) -> &'a mut [MaybeUninit<u8>] {
        Unique::vacancy(self).project()
    }

    #[inline(always)]
    pub(crate) fn project<T, W: TailSlot>(self, extra: usize) -> Bank<'a, MaybeUninit<T>, W> {
        Unique::vacancy(self).fresh(extra).project()
    }
}

impl TraceBody<'_> {
    /// Only an admitted live bank or LAB extension owns this many bytes.
    #[inline(always)]
    pub(super) fn bank_storage<T: SafeTraceable, W: TailSlot>(
        &mut self,
        bytes: usize,
    ) -> Bank<'_, T, W> {
        Unique::bank(self, bytes).project()
    }

    /// Disposal owns the prefix including its alignment padding, never
    /// adjacent cells or the physical tail of a variable-sized payload.
    #[inline(always)]
    pub(super) fn retiring_prefix<T: SafeTraceable>(&mut self) -> &mut Prefix<T> {
        Unique::retiring(self).project()
    }
}

/// Real initialized header for the rollback tests. The body may stay
/// uninitialized. No test may reinterpret arbitrary bytes as a header.
#[cfg(test)]
#[repr(C, align(8))]
pub(super) struct TestCell {
    pub(super) header: GcHeader,
    body: [MaybeUninit<u8>; 64 - HEADER_SIZE],
}

#[cfg(test)]
impl TestCell {
    pub(super) fn new() -> Self {
        Self {
            header: GcHeader::new_free(64),
            body: [MaybeUninit::uninit(); 64 - HEADER_SIZE],
        }
    }

    pub(super) fn storage<T, W: TailSlot>(&mut self) -> Bank<'_, MaybeUninit<Prefix<T>>, W> {
        Unique::test_cell(self).fresh(0).project()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn span<W>(words: &[W]) -> Shared<'_, [W]> {
        Shared::borrowed(words)
    }

    #[test]
    #[should_panic(expected = "storage exceeds reservation")]
    fn storage_cannot_borrow_the_next_cell() {
        let mut slot = TestCell::new();
        let _ = slot.storage::<[u64; 8], u8>();
    }

    #[test]
    fn scalar_edit_respects_both_kinds_of_prefix_padding() {
        #[repr(transparent)]
        struct Tiny(u8);
        impl SafeTraceable for Tiny {
            const TYPE_TAG: u8 = 1;
            fn trace_slots_safe(&mut self, _: &mut crate::BodyTracer<'_>) {}
        }
        let _guard = crate::compressed::CAGE_TEST_LOCK.lock().unwrap();
        let mut heap = crate::GcHeap::new().unwrap();
        let edge = heap
            .alloc_old_trailing_with_roots(Tiny(17), 3, &mut |_| {})
            .unwrap();
        // Header + byte + three bytes of prefix padding + three tail
        // bytes + one byte of final cell padding.
        assert_eq!(heap.borrow_current(edge).size_bytes(), 16);
        let start = edge
            .as_header_ptr()
            .cast::<u8>()
            .wrapping_add(size_of::<Prefix<Tiny>>());
        heap.borrow_current(edge)
            .with_current_body("scalar edit", |mut body| {
                body.append_bytes::<Tiny>(0, &[1, 2, 3]);
                let (fixed, slots) = body.units::<Tiny, u8>(4, 3);
                assert_eq!(fixed.0, 17);
                assert_eq!(slots.as_ptr(), start);
                assert_eq!(slots, &[1, 2, 3]);
                fixed.0 = 29;
                body.append_bytes::<Tiny>(1, &[41]);
                let (fixed, slots) = body.units::<Tiny, u8>(4, 3);
                assert_eq!(fixed.0, 29);
                assert_eq!(slots, &[1, 41, 3]);
                assert!(
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let _ = body.units::<Tiny, u8>(3, 4);
                    }))
                    .is_err()
                );
            });
    }

    #[test]
    fn shared_ranges_preserve_atomic_aliases_and_empty_slices() {
        let words = [const { AtomicU32::new(1) }; 3];
        let view = span(&words[1..2]).read();
        words[1].store(8, Ordering::Release);
        assert_eq!(view.len(), 1);
        assert_eq!(view[0].load(Ordering::Acquire), 8);
        assert!(span(&words[3..]).read().is_empty());
        assert_eq!(span(&[()]).read(), &[()]);
        assert_eq!(size_of::<Shared<'_, u64>>(), size_of::<usize>());
        assert_eq!(size_of::<Unique<'_, u64>>(), size_of::<usize>());
    }
}
