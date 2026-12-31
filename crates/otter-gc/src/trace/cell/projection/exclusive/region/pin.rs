//! Select exact physical targets while retaining the originating borrow.
//!
//! # Contents
//! - [Shared] follows a page pin or a registered cell to a readable field.
//! - Only the winner of a nursery claim may take the typed source storage.
//! - [Tail] carries a physical bound without permission to read arbitrary bytes.
//! - [Unique] consumes a reservation, a field edit or an installation.
//! - [Parts] splits one page extent into typed, non-overlapping grants.
//! - A fixed edit, append, restore and trim each select their own representation.
//!
//! # Invariants
//! No constructor accepts a detached pointer. Arithmetic preserves the
//! source mapping's provenance. Rebinding cannot lengthen the loan. A
//! byte reservation includes padding, a typed tail excludes it.
//!
//! # See also
//! [super] binds the final permissions to Rust references.

#![forbid(unsafe_code)]

use super::{
    Bank, CELL_SIZE, Disposal, Fixed, GcHeader, HEADER_SIZE, MaybeUninit, OWNED, SafeTraceable,
    Storage, TailSlot, TraceBody, Vacancy,
};
use crate::page::Prefix;
use crate::trace::cell::{ClaimedCell, EvacuationTarget, SpaceKind};
use std::{marker::PhantomData, num::NonZeroU32, ptr::NonNull};

/// Turn a pinned index into a physical address only when selecting a
/// specific projection. The mapping supplies the pointer provenance.
#[inline(always)]
fn location(site: NonZeroU32) -> NonNull<u8> {
    NonNull::new(crate::compressed::cage_base().wrapping_add(site.get() as usize))
        .expect("pinned cell")
}

pub(super) struct Shared<'a, T: ?Sized> {
    base: NonNull<T>,
    pin: PhantomData<&'a T>,
}

pub(super) struct Unique<'a, T: ?Sized> {
    base: NonNull<T>,
    pin: PhantomData<&'a mut T>,
}

impl<'a, T: ?Sized> Shared<'a, T> {
    #[inline(always)]
    pub(super) fn into_ptr(self) -> NonNull<T> {
        self.base
    }

    #[cfg(test)]
    pub(super) fn borrowed(value: &'a T) -> Self {
        Self {
            base: NonNull::from(value),
            pin: PhantomData,
        }
    }
}

impl<'a> Shared<'a, GcHeader> {
    #[inline(always)]
    pub(super) fn header(body: super::HeaderPin<'a>) -> Self {
        Self {
            base: location(body.site()).cast(),
            pin: PhantomData,
        }
    }

    #[inline(always)]
    pub(super) fn fixed<T: SafeTraceable>(body: &TraceBody<'a>) -> Shared<'a, T> {
        Shared {
            base: at(location(body.site), HEADER_SIZE),
            pin: PhantomData,
        }
    }

    #[inline(always)]
    pub(super) fn atomic<T: SafeTraceable, W: super::SnapshotWord>(
        field: super::AtomicField<'a, T, W>,
    ) -> Shared<'a, W::Atomic> {
        let (body, offset) = field.into_parts();
        Shared {
            base: at(location(body.site), HEADER_SIZE + offset),
            pin: PhantomData,
        }
    }
}

impl crate::heap::scavenger::NurseryAccess<'_> {
    /// A worker consumes the slot's pause permission. Only a successful
    /// claim lends the source owner and the borrow ends before control returns.
    #[inline(always)]
    pub(crate) fn evacuation_target<R>(
        self,
        table: &crate::trace::TraceTable,
        force_promotion: bool,
        visit: impl for<'pin> FnOnce(EvacuationTarget<'pin>) -> R,
    ) -> R {
        let body = self.into_body();
        let page = body.page();
        visit(match page.space() {
            SpaceKind::Old | SpaceKind::Large => EvacuationTarget::Old,
            SpaceKind::NewLarge => EvacuationTarget::Large(body.header_pin()),
            SpaceKind::NewTo => EvacuationTarget::Survivor,
            SpaceKind::NewFrom => {
                let source = body.header();
                let raw = body.raw();
                let layout =
                    table.layouts[source.type_tag() as usize].expect("registered nursery type");
                match source.claim_copy(page, raw, layout.minimum_bytes) {
                    Err(copy) => EvacuationTarget::Forwarded(copy),
                    Ok((claim, size)) => {
                        let promote = force_promotion || page.survived(raw);
                        EvacuationTarget::Claimed {
                            cell: ClaimedCell {
                                claim,
                                source: crate::trace::cell::MoveSource {
                                    pin: body.header_pin(),
                                    aligned: size,
                                    layout,
                                },
                            },
                            promote,
                        }
                    }
                }
            }
        })
    }
}

/// A physical bound is not a byte slice. A layout selects either one
/// initialized slot or a sequence before a readable grant can exist.
pub(in crate::trace::cell::projection) struct Tail<'a, T> {
    site: NonZeroU32,
    bytes: u32,
    pin: PhantomData<&'a TraceBody<'a>>,
    layout: PhantomData<fn(T) -> T>,
}

impl<'a> TraceBody<'a> {
    #[inline(always)]
    pub(in crate::trace::cell::projection) fn tail<T>(&self, bytes: usize) -> Tail<'a, T> {
        Tail {
            site: self.site,
            bytes: u32::try_from(bytes).expect("tail extent"),
            pin: PhantomData,
            layout: PhantomData,
        }
    }
}

const _: () = assert!(size_of::<Option<Tail<'_, ()>>>() == 8);

impl<'a, T> Tail<'a, T> {
    #[inline(always)]
    pub(in crate::trace::cell::projection) fn bytes(&self) -> usize {
        self.bytes as usize
    }

    #[inline(always)]
    pub(super) fn sequence<W>(&self, count: usize) -> Shared<'a, [W]> {
        const {
            assert!(size_of::<W>() != 0);
        }
        assert!(size_of::<T>().is_multiple_of(align_of::<W>()));
        assert!(
            count <= self.bytes() / size_of::<W>(),
            "short inline sequence"
        );
        Shared {
            base: NonNull::slice_from_raw_parts(
                at(location(self.site), size_of::<Prefix<T>>()),
                count,
            ),
            pin: PhantomData,
        }
    }

    #[inline(always)]
    pub(super) fn element<W>(&self, index: usize) -> Shared<'a, W> {
        const {
            assert!(size_of::<W>() != 0);
            assert!(size_of::<T>().is_multiple_of(align_of::<W>()));
        }
        assert!(
            index < self.bytes() / size_of::<W>(),
            "slot outside physical tail"
        );
        Shared {
            base: at(
                location(self.site),
                size_of::<Prefix<T>>() + index * size_of::<W>(),
            ),
            pin: PhantomData,
        }
    }
}

impl<T: ?Sized> Unique<'_, T> {
    #[inline(always)]
    pub(super) fn into_ptr(self) -> NonNull<T> {
        self.base
    }
}

/// A fixed grant and a tail grant always come from one checked split.
/// In particular a reference to the fixed value never supplies provenance
/// for any element of the tail.
pub(super) struct Parts<'a, T, W> {
    fixed: Unique<'a, T>,
    tail: Unique<'a, [W]>,
}
impl<'a, T, W> Parts<'a, T, W> {
    #[inline(always)]
    pub(super) fn project(self) -> Bank<'a, T, W> {
        Bank {
            fixed: self.fixed.project(),
            tail: self.tail.project(),
        }
    }
}

impl<'a> crate::trace::cell::MoveSource<'a> {
    /// The claim covers exactly one record, excluding the shared header.
    #[inline(always)]
    pub(super) fn record<T: SafeTraceable, W: TailSlot, const N: usize>(
        self,
    ) -> Unique<'a, MaybeUninit<Storage<Fixed<T>, [W; N]>>> {
        assert_eq!(
            self.aligned,
            HEADER_SIZE + size_of::<Storage<Fixed<T>, [W; N]>>()
        );
        Unique {
            base: at(location(self.pin.site()), HEADER_SIZE),
            pin: PhantomData,
        }
    }

    /// The atomic claim excludes every other user of this payload. The
    /// still-shared source header lies entirely outside the transfer.
    #[inline(always)]
    pub(super) fn take_storage<T: SafeTraceable, W: TailSlot>(
        self,
        extra: usize,
    ) -> Parts<'a, MaybeUninit<Fixed<T>>, W> {
        let span: Unique<'_, [MaybeUninit<u8>]> = Unique {
            base: slice(
                at(location(self.pin.site()), HEADER_SIZE),
                self.aligned - HEADER_SIZE,
            ),
            pin: PhantomData,
        };
        span.storage(extra)
    }
}

impl<'a> Unique<'a, [MaybeUninit<u8>]> {
    #[inline(always)]
    pub(super) fn vacancy(slot: Vacancy<'a>) -> Self {
        let (site, len) = slot.into_extent();
        Self {
            base: slice(location(site).cast(), len),
            pin: PhantomData,
        }
    }

    #[inline(always)]
    pub(super) fn records<R>(self) -> Unique<'a, [MaybeUninit<R>]> {
        assert!(size_of::<R>() != 0 && self.base.len().is_multiple_of(size_of::<R>()));
        assert!(self.base.cast::<R>().is_aligned());
        Unique {
            base: slice(self.base.cast(), self.base.len() / size_of::<R>()),
            pin: PhantomData,
        }
    }

    #[inline(always)]
    pub(super) fn fresh<T, W: TailSlot>(self, extra: usize) -> Parts<'a, MaybeUninit<T>, W> {
        const {
            assert!(CELL_SIZE.is_multiple_of(align_of::<T>()));
            assert!(CELL_SIZE.is_multiple_of(align_of::<W>()));
        }
        let len = self.base.len();
        assert!(len.is_multiple_of(CELL_SIZE));
        self.parts::<MaybeUninit<T>, W>(extra, true)
    }

    #[inline(always)]
    fn clear_suffix(&mut self, start: usize) {
        let suffix: Unique<'_, [MaybeUninit<u8>]> = Unique {
            base: slice(at(self.base.cast(), start), self.base.len() - start),
            pin: PhantomData,
        };
        suffix.project().fill(MaybeUninit::new(0));
    }

    #[inline(always)]
    pub(super) fn bank<T: SafeTraceable, W: TailSlot>(
        body: &'a mut TraceBody<'_>,
        bytes: usize,
    ) -> Parts<'a, T, W> {
        const {
            assert!(size_of::<W>() == CELL_SIZE && align_of::<W>() == CELL_SIZE);
        }
        let start = at(location(body.site), HEADER_SIZE);
        let len = size_of::<T>().checked_add(bytes).expect("bank overflow");
        Self {
            base: slice(start, len),
            pin: PhantomData,
        }
        .storage(bytes)
    }

    #[inline(always)]
    pub(super) fn retiring<T: SafeTraceable>(body: &'a mut TraceBody<'_>) -> Unique<'a, Prefix<T>> {
        assert!(size_of::<Prefix<T>>() <= body.header().size_bytes() as usize);
        Unique {
            base: location(body.site).cast(),
            pin: PhantomData,
        }
    }

    #[inline(always)]
    fn storage<T, W: TailSlot>(self, extra: usize) -> Parts<'a, T, W> {
        self.parts::<T, W>(extra, false)
    }

    #[inline(always)]
    fn parts<T, W: TailSlot>(mut self, extra: usize, fresh: bool) -> Parts<'a, T, W> {
        let prefix = size_of::<T>();
        assert!(prefix.is_multiple_of(align_of::<W>()));
        assert!(extra.is_multiple_of(size_of::<W>()));
        let capacity = self.base.len() & !(align_of::<(T, W)>() - 1);
        assert!(
            prefix <= capacity && extra <= capacity - prefix,
            "storage exceeds reservation"
        );
        assert!(
            self.base.cast::<(T, W)>().is_aligned(),
            "misaligned storage"
        );
        // Materialize initialized slots before issuing either loan. A
        // header-only reservation must leave the remaining run untouched.
        if fresh && extra != 0 {
            let start = prefix + if W::ZERO { 0 } else { extra };
            if start != self.base.len() {
                self.clear_suffix(start);
            }
        }
        let tail = at(self.base.cast(), prefix);
        Parts {
            fixed: Unique {
                base: self.base.cast(),
                pin: PhantomData,
            },
            tail: Unique {
                base: slice(tail, extra / size_of::<W>()),
                pin: PhantomData,
            },
        }
    }
}

impl<'a, T> Unique<'a, Disposal<T>> {
    #[inline(always)]
    pub(super) fn withdraw(slot: &'a mut Prefix<T>, bytes: u32) -> Self {
        const {
            assert!(HEADER_SIZE == 8);
            assert!(HEADER_SIZE.is_multiple_of(align_of::<T>()));
            assert!(size_of::<Disposal<T>>() == HEADER_SIZE + size_of::<T>());
            assert!(align_of::<Disposal<T>>() == align_of::<T>());
        }
        slot.header = GcHeader::new(OWNED, bytes);
        Self {
            base: NonNull::from(slot).cast(),
            pin: PhantomData,
        }
    }
}

impl<'a> Unique<'a, [MaybeUninit<u8>]> {
    #[inline(always)]
    pub(super) fn fixed<T: SafeTraceable>(body: &'a mut TraceBody<'_>) -> Unique<'a, T> {
        Unique {
            base: at(location(body.site), HEADER_SIZE),
            pin: PhantomData,
        }
    }

    #[inline(always)]
    pub(super) fn restore<T, F>(
        body: &'a mut TraceBody<'_>,
        field: crate::GcField<T, F>,
    ) -> Unique<'a, MaybeUninit<F>> {
        Unique {
            base: at(location(body.site), HEADER_SIZE + field.offset()),
            pin: PhantomData,
        }
    }

    #[inline(always)]
    pub(super) fn append<T: SafeTraceable>(
        body: &'a mut TraceBody<'_>,
        start: usize,
        len: usize,
    ) -> Self {
        Self {
            base: slice(at(location(body.site), size_of::<Prefix<T>>() + start), len),
            pin: PhantomData,
        }
    }

    #[inline(always)]
    pub(super) fn units<T: SafeTraceable, W: crate::heap::InlineWord>(
        body: &'a mut TraceBody<'_>,
        bytes: usize,
        count: usize,
    ) -> Parts<'a, Fixed<T>, W> {
        const {
            assert!(align_of::<GcHeader>() == 4);
            assert!(size_of::<Fixed<T>>() == crate::page::fixed_bytes::<T>());
            assert!(align_of::<W>() <= align_of::<Fixed<T>>());
        }
        // Every cell ends on a CELL_SIZE boundary. Include its alignment
        // padding in capacity, never in the caller's logical count.
        assert!(count <= bytes / size_of::<W>(), "short inline sequence");
        let len = crate::page::align_up(size_of::<Fixed<T>>() + bytes, CELL_SIZE);
        Self {
            base: slice(at(location(body.site), HEADER_SIZE), len),
            pin: PhantomData,
        }
        .storage(count * size_of::<W>())
    }

    #[inline(always)]
    pub(super) fn trim<T: crate::heap::DensePayload>(
        body: &'a mut TraceBody<'_>,
    ) -> Parts<'a, GcHeader, MaybeUninit<u64>> {
        let bytes = size_of::<T>() + CELL_SIZE;
        assert!(
            bytes <= body.header().payload_size() as usize,
            "short trim window"
        );
        Self {
            base: slice(location(body.site).cast(), HEADER_SIZE + bytes),
            pin: PhantomData,
        }
        .storage(bytes)
    }
}

/// Resolve from the original mapping, never from a header reference.
/// Only this module handles the address. A pin alone grants no read.
#[inline(always)]
fn at<W>(base: NonNull<u8>, offset: usize) -> NonNull<W> {
    let address = base
        .map_addr(|addr| addr.checked_add(offset).expect("page address overflow"))
        .cast::<W>();
    debug_assert!(address.is_aligned(), "misaligned cell field");
    address
}

/// Only checked physical extents may add slice metadata. A grant for one
/// field cannot be widened into a sequence after it has been created.
#[inline(always)]
fn slice<W>(base: NonNull<W>, count: usize) -> NonNull<[W]> {
    const { assert!(size_of::<W>() != 0) };
    assert!(
        count <= isize::MAX as usize / size_of::<W>(),
        "oversized page projection"
    );
    NonNull::slice_from_raw_parts(base, count)
}

#[cfg(test)]
impl<'a> Unique<'a, [MaybeUninit<u8>]> {
    fn test_words(words: &'a mut [u64]) -> Self {
        let len = size_of_val(words);
        Self {
            base: slice(NonNull::from(words).cast(), len),
            pin: PhantomData,
        }
    }

    fn test_uninit(words: &'a mut MaybeUninit<[u64; 3]>) -> Self {
        let len = size_of_val(words);
        Self {
            base: slice(NonNull::from(words).cast(), len),
            pin: PhantomData,
        }
    }

    pub(super) fn test_cell(cell: &'a mut super::TestCell) -> Self {
        Self {
            base: slice(NonNull::from(cell).cast(), size_of::<super::TestCell>()),
            pin: PhantomData,
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fresh_storage_preserves_the_prefix_and_clears_only_the_required_suffix() {
        #[repr(align(8))]
        struct Aligned([u8; 24]);
        let mut bytes = Aligned([0xab; 24]);
        for clear_from in [19, 16] {
            let extent = Unique {
                base: slice(NonNull::from(&mut bytes.0).cast::<MaybeUninit<u8>>(), 24),
                pin: PhantomData,
            };
            if clear_from == 19 {
                let _ = extent.fresh::<[u64; 2], MaybeUninit<u8>>(3);
            } else {
                let _ = extent.fresh::<[u64; 2], u8>(3);
            }
            assert!(bytes.0[..clear_from].iter().all(|&b| b == 0xab));
            assert!(bytes.0[clear_from..].iter().all(|&b| b == 0));
        }
    }

    #[test]
    #[should_panic(expected = "storage exceeds reservation")]
    fn a_partial_last_word_does_not_cover_alignment_padding() {
        #[repr(align(8))]
        struct Aligned([MaybeUninit<u8>; 9]);
        let mut bytes = Aligned([MaybeUninit::uninit(); 9]);
        let extent = Unique {
            base: NonNull::from(&mut bytes.0[..]),
            pin: PhantomData,
        };
        let _ = extent.storage::<MaybeUninit<u64>, MaybeUninit<u8>>(1);
    }

    #[test]
    #[should_panic(expected = "oversized page projection")]
    fn invalid_metadata_is_rejected_before_creating_a_reference() {
        let _ = slice(
            NonNull::from(&1_u64),
            isize::MAX as usize / size_of::<u64>() + 1,
        );
    }
    #[test]
    fn fresh_tail_excludes_padding_and_neighboring_cells() {
        let mut words = [u64::MAX; 5];
        let cell = Unique::test_words(&mut words[1..4])
            .fresh::<[u64; 2], u16>(6)
            .project();
        assert_eq!(cell.tail, &[0; 3]);
        cell.fixed.write([1, 2]);
        cell.tail[2] = 42;
        assert_eq!(words[0], u64::MAX);
        assert_eq!(words[1], 1);
        assert_eq!(words[2], 2);
        assert_eq!(&words[3].to_ne_bytes()[6..], &[0, 0]);
        assert_eq!(words[4], u64::MAX);
    }

    #[test]
    fn odd_sized_prefix_keeps_its_padding_out_of_the_payload_tail() {
        struct Tiny(u8);
        impl crate::SafeTraceable for Tiny {
            const TYPE_TAG: u8 = 1;
            fn trace_slots_safe(&mut self, _: &mut crate::BodyTracer<'_>) {}
        }
        // The five bytes would overlap the next cell if allocation accounted
        // only for the fields and skipped the prefix's final padding.
        let len = crate::GcHeap::cell_bytes::<Tiny>(5);
        assert_eq!(len, 24);
        let mut words = MaybeUninit::<[u64; 3]>::uninit();
        let slot = Unique::test_uninit(&mut words)
            .fresh::<Prefix<Tiny>, u8>(5)
            .project();
        let prefix = slot.fixed.write(Prefix {
            header: GcHeader::new(1, len as u32),
            fixed: Tiny(19),
        });
        slot.tail.copy_from_slice(&[1, 2, 3, 4, 5]);
        assert_eq!(prefix.fixed.0, 19);
        let base = std::ptr::from_ref(&prefix.fixed).addr();
        assert_eq!(
            slot.tail.as_ptr().addr() - base,
            crate::page::fixed_bytes::<Tiny>()
        );
        assert_eq!(prefix.header.pinned_tail_bytes::<Tiny>(), Some(12));
        assert_eq!(slot.tail, &[1, 2, 3, 4, 5]);
    }

    #[test]
    fn fresh_header_leaves_the_remaining_run_untouched() {
        let mut words = [u64::MAX; 3];
        Unique::test_words(&mut words)
            .fresh::<u64, MaybeUninit<u8>>(0)
            .project()
            .fixed
            .write(7);
        assert_eq!(words, [7, u64::MAX, u64::MAX]);
    }
}
