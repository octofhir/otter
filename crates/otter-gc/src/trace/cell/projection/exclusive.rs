//! Exclusive projections for the mutator and stopped collector.
//!
//! # Contents
//! - [owner] consumes a complete prefix on rollback and disposal.
//! - Fresh reservations and live edits use the same typed storage layout.
//! - Write pins edit fixed fields and bounded scalar or byte ranges.
//! - Scalar prefixes and word banks split from their typed storage borrow.
//! - Opaque reservations and initialized words retain distinct element types.
//! - Stopped walks match the registered payload and its exact tracing plan.
//! - Private slab trimming shifts only the fixed payload into its first word.
//! - Image repair projects one opaque field and never borrows its copied owner.
//!
//! # Invariants
//! Only this module can split a mutable cell. Every entry chooses the
//! representation before splitting, including whether reading a slot is legal.
//! A shared tail remains inaccessible even during a stopped fixed-body edit.
//!
//! # See also
//! - The parent module owns shared projections and the mapping provenance.

mod owner;
pub(super) mod region;
pub(crate) use owner::Owner;

use super::{
    GcHeader, HEADER_SIZE, RawGc, SafeTraceable, TraceBody, check_mutable_bank, check_units,
};
use crate::page::CELL_SIZE;
use std::mem::MaybeUninit;

impl<T: SafeTraceable> crate::heap::WritePin<'_, T> {
    #[inline(always)]
    pub(crate) fn project(&mut self) -> &mut T {
        self.body().edit_fixed()
    }
    /// Admit the exact byte interval before editing its representation.
    /// Never borrow earlier bytes that older views might still reference.
    #[inline]
    pub(crate) fn write_bytes(&mut self, start: usize, bytes: &[u8], prepare: impl FnOnce(&mut T)) {
        let end = start.checked_add(bytes.len()).expect("byte tail overflow");
        assert!(end <= self.tail_bytes(), "short byte tail");
        prepare(self.project());
        self.body().append_bytes::<T>(start, bytes);
    }
}

impl<'a, T: crate::heap::DensePayload> crate::heap::publication::WordSpan<'a, '_, T> {
    #[inline(always)]
    pub(crate) fn extend(self) -> (&'a mut T, &'a mut [u64]) {
        let (pin, bytes) = self.into_parts();
        let start = pin.tail_bytes();
        pin.body().zero_extension::<T>(start, bytes);
        word_bank(pin.body(), bytes)
    }

    #[inline(always)]
    pub(crate) fn project(self) -> (&'a mut T, &'a mut [u64]) {
        const {
            assert!(size_of::<T>().is_multiple_of(align_of::<u64>()));
        }
        let (pin, bytes) = self.into_parts();
        word_bank(pin.body(), bytes)
    }
}
impl<'a, T: crate::heap::WordPayload<Word = u64>> crate::heap::publication::WordSpan<'a, '_, T> {
    #[inline(always)]
    pub(crate) fn bank(self) -> (&'a mut T, &'a mut [u64]) {
        const { check_mutable_bank::<T>() };
        let (pin, bytes) = self.into_parts();
        word_bank(pin.body(), bytes)
    }
}

impl<T, U: crate::heap::WordPayload<Word = u64>>
    crate::heap::publication::SuffixGrant<'_, '_, '_, T, U>
{
    #[inline(always)]
    pub(crate) fn apply(self) {
        use crate::heap::publication::SuffixAccess;
        use crate::trace::{WordTrace, WordWalk};
        use std::sync::atomic::{AtomicU64, Ordering};
        const {
            assert!(U::LAYOUT_LOCKED && size_of::<U>().is_multiple_of(align_of::<AtomicU64>()));
        }
        let Some(WordTrace(WordWalk::Initialized(visit))) = U::WORD_TRACE else {
            panic!("unregistered property suffix");
        };
        let (op, mut body, tail) = self.into_parts();
        let count = tail / size_of::<u64>();
        debug_assert!(!body.header().is_young());
        match op {
            SuffixAccess::Store(_, index, bits) => {
                body.atomic_word::<U>(tail, index)
                    .store(bits, Ordering::Release);
            }
            SuffixAccess::Clear(_, bits) => {
                for word in body.tail::<U>(tail).prefix::<AtomicU64>(count) {
                    word.store(bits, Ordering::Relaxed);
                }
            }
            SuffixAccess::Trace(_, tracer) => {
                body.pinned_header().with_layout_lock(|| {
                    let (_, words) = word_bank::<U, u64>(&mut body, tail);
                    for word in words {
                        visit(word, tracer);
                    }
                });
            }
        }
    }
}

impl<'page> super::super::TraceCell<'page> {
    #[inline(always)]
    fn registered<T: SafeTraceable>(&mut self) -> &mut TraceBody<'page> {
        assert_eq!(
            self.layout.ty,
            std::any::TypeId::of::<T>(),
            "wrong registered GC payload type"
        );
        &mut self.body
    }

    #[inline(always)]
    pub(in crate::trace) fn project<T: SafeTraceable>(&mut self) -> &mut T {
        self.registered::<T>().edit_fixed()
    }

    #[inline(always)]
    pub(in crate::trace::cell) fn dense_words<T: SafeTraceable>(&mut self) -> (&mut T, &mut [u64]) {
        assert!(matches!(
            T::WORD_TRACE,
            Some(crate::trace::WordTrace(crate::trace::WordWalk::Exclusive(
                _
            )))
        ));
        let bytes = self.body.word_tail::<T>().bytes();
        word_bank(self.registered::<T>(), bytes)
    }

    /// Only the registered compressed prefix is writable. Slice offsets,
    /// code units and layout padding never become relocation slots.
    #[inline(always)]
    pub(in crate::trace::cell) fn handle_words<T: SafeTraceable>(
        &mut self,
        trace_and_count: impl FnOnce(&mut T) -> usize,
    ) -> (&mut T, &mut [u32]) {
        let body = self.registered::<T>();
        // Visit the fixed fields before choosing the length. No tail
        // reference may exist until the callback has completed.
        let count = trace_and_count(body.edit_fixed());
        if count == 0 {
            return (body.edit_fixed(), &mut []);
        }
        let bytes = super::handle_bytes::<T>(body.header(), count);
        body.units(bytes, count)
    }

    /// The registration binds this projection to an initialized word payload.
    #[inline(always)]
    pub(in crate::trace::cell) fn initialized_words<T: SafeTraceable>(
        &mut self,
    ) -> (&mut T, &mut [u64]) {
        assert!(matches!(
            T::WORD_TRACE,
            Some(crate::trace::WordTrace(
                crate::trace::WordWalk::Initialized(_)
            ))
        ));
        let bytes = self.body.word_tail::<T>().bytes();
        word_bank(self.registered::<T>(), bytes)
    }
}

#[inline(always)]
fn edit_scalar_tail<'a, T: SafeTraceable, W: crate::heap::InlineWord>(
    body: &'a mut TraceBody<'_>,
    bytes: usize,
    n: usize,
) -> (&'a mut T, &'a mut [W]) {
    const {
        assert!(!T::CONCURRENT_MARKING && !T::LAYOUT_LOCKED);
    }
    check_units::<T, W>(n, bytes);
    body.units(bytes, n)
}

impl<T: SafeTraceable> crate::heap::WritePin<'_, T> {
    #[inline(always)]
    pub(crate) fn edit_units<W: crate::heap::InlineWord>(
        &mut self,
        layout: crate::heap::publication::UnitLayout<T, W>,
    ) -> (&mut T, &mut [W]) {
        let bytes = self.tail_bytes();
        let body = self.body();
        let n = layout.count(body.read_typed());
        edit_scalar_tail(body, bytes, n)
    }
}

impl<T: SafeTraceable, W: crate::heap::InlineWord> crate::heap::publication::ChildEdit<'_, T, W> {
    /// The owner grants sole access to this child. Validate
    /// its declared count against the live cell before creating either borrow.
    #[inline(always)]
    pub(crate) fn edit_units<R>(self, edit: impl FnOnce(&mut T, &mut [W]) -> R) -> R {
        let (pin, count) = self.into_parts();
        pin.with_current_extent("edit_units", |mut body, bytes| {
            let n = count(body.read_typed());
            let (header, units) = edit_scalar_tail(&mut body, bytes, n);
            edit(header, units)
        })
    }
}

/// Every grant here owns the complete word bank and fixed payload. The
/// eight-byte bank starts on the next cell boundary. Its slice excludes
/// the fixed payload and all adjacent cells.
#[inline(always)]
fn word_bank<'a, T: SafeTraceable, W: crate::heap::TailSlot>(
    body: &'a mut TraceBody<'_>,
    bytes: usize,
) -> (&'a mut T, &'a mut [W]) {
    const {
        assert!(size_of::<W>() == CELL_SIZE);
        assert!(align_of::<W>() == CELL_SIZE);
    }
    // The erased trace wrapper is instantiated for all registered types,
    // including types for which this particular word walk is unreachable.
    assert!(align_of::<T>() <= CELL_SIZE && size_of::<T>().is_multiple_of(CELL_SIZE));
    let storage = body.bank_storage::<T, W>(bytes);
    (storage.fixed, storage.tail)
}

impl<T> super::Restoring<'_, T> {
    /// The restore visit checked the registration and body extent. Derive
    /// only the destination field, even when the rest of T is still invalid.
    #[inline]
    pub(super) fn field_slot<F>(&mut self, field: crate::GcField<T, F>) -> &mut MaybeUninit<F> {
        self.body.restore_slot(field)
    }
}

impl<T: crate::heap::DensePayload> crate::heap::PrefixTrim<'_, T> {
    /// The consumed grant owns the header, fixed payload and one removable
    /// word. End each borrow before changing the representation it covers.
    #[inline]
    pub(crate) fn commit(self) -> RawGc {
        const {
            assert!(HEADER_SIZE == size_of::<u64>());
            assert!(size_of::<T>().is_multiple_of(HEADER_SIZE));
        }
        let (mut body, repair) = self.into_parts();
        repair(body.edit_fixed());
        let window = body.trim_window::<T>();
        let moved = std::mem::replace(window.fixed, GcHeader::new_free(HEADER_SIZE as u32));
        let words = window.tail;
        words.copy_within(..size_of::<T>() / HEADER_SIZE, 1);
        words[0].write(moved.into_trimmed_word());
        RawGc(words.as_ptr().addr() as u32)
    }
}
