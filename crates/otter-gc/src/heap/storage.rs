//! Typed inline storage for numeric payloads and mixed array slabs.
//!
//! # Contents
//! - [BirthWords] preserves the initializer’s storage type through publication.
//! - [TailSlot] binds the physical width and initialization policy.
//! - [GcHeap::try_alloc_inline_storage_no_collect] and
//!   [GcHeap::alloc_diagnostic_inline_storage] use the same checked plan.
//! - [GcHeap::alloc_old_inline_storage] charges one exact old-space cell.
//! - [GcHeap::alloc_old_shared_words] installs complete tenured banks.
//! - [SharedWord] permits a rooted native window to span a stopped trace.
//! - [SlabPayload] selects one input type. [SlabWriter] checks full initialization.
//! - [WordPayload] fixes the read representation of published words.
//! - [GcHeap::alloc_inline_storage_at_site] and [CellCarve::place_inline_storage]
//!   lend an unpublished array its exact reservation.
//!
//! # Invariants
//! A sealed slot is either an unsigned integer zeroed before borrowing or
//! a MaybeUninit slot that never implies readable contents. The fixed body
//! and tail are disjoint. No allocation header or alignment padding is lent.
//!
//! # See also
//! [super::inline_words] handles infallible per-word encoding.

#![forbid(unsafe_code)]

use super::{CellCarve, GcHeap, InitRead, Initialize, PendingRoots, SitePlacement};
use crate::{Gc, OutOfMemory, SafeTraceable};
use std::mem::MaybeUninit;

mod private {
    pub trait Sealed {}
    impl Sealed for super::SharedWord {}
    impl<W: crate::heap::InlineWord> Sealed for W {}
    impl Sealed for u64 {}
    impl<W: crate::heap::InlineWord> Sealed for std::mem::MaybeUninit<W> {}
    impl Sealed for std::mem::MaybeUninit<u64> {}
}

/// A sequential writer ends its borrow before the birth walk reads the bank.
pub enum BirthWords<'a> {
    None,
    Sequential,
    Initialized(&'a mut [u64]),
}

pub trait TailSlot: private::Sealed + Copy {
    /// Initial state of a fixed array. Spare slots are always zero, even
    /// when the writer initializes the logical prefix sequentially.
    fn fresh_array<const N: usize>(used: usize) -> [Self; N];
    /// Only an actual slab allocation can lend its reserve to a birth trace.
    #[inline(always)]
    fn trace_words(_: &mut [Self]) -> BirthWords<'_> {
        BirthWords::None
    }
    /// Clear before borrowing an initialized slice.
    const ZERO: bool;
    /// A writer can copy edges even when given zeroed random-access slots.
    const TRACE_BIRTH: bool = !Self::ZERO;
}
impl<W: crate::heap::InlineWord> TailSlot for W {
    #[inline(always)]
    fn fresh_array<const N: usize>(_: usize) -> [Self; N] {
        [Self::default(); N]
    }
    const ZERO: bool = true;
}
impl TailSlot for u64 {
    #[inline(always)]
    fn fresh_array<const N: usize>(_: usize) -> [Self; N] {
        [0; N]
    }
    const TRACE_BIRTH: bool = true;
    #[inline(always)]
    fn trace_words(slots: &mut [Self]) -> BirthWords<'_> {
        BirthWords::Initialized(slots)
    }
    const ZERO: bool = true;
}
impl<W: crate::heap::InlineWord> TailSlot for MaybeUninit<W> {
    #[inline(always)]
    fn fresh_array<const N: usize>(used: usize) -> [Self; N] {
        let mut slots = [Self::uninit(); N];
        slots[used..].fill(Self::new(W::default()));
        slots
    }
    const ZERO: bool = false;
}
impl TailSlot for MaybeUninit<u64> {
    #[inline(always)]
    fn fresh_array<const N: usize>(used: usize) -> [Self; N] {
        debug_assert_eq!(used, N);
        [Self::uninit(); N]
    }
    #[inline(always)]
    fn trace_words(_: &mut [Self]) -> BirthWords<'_> {
        BirthWords::Sequential
    }
    const ZERO: bool = false;
}

/// Representation a published tail can lend to a shared reader.
pub trait PublishedWord: private::Sealed {}
impl PublishedWord for SharedWord {}

/// Opaque word whose interior may be forwarded while a native call holds
/// its tenured window. Only a stopped trace may rewrite a shared offset.
#[repr(transparent)]
pub struct SharedWord(std::cell::Cell<u64>);

impl SharedWord {
    /// Reload the current bits. A collection may have forwarded the value.
    #[inline]
    pub fn get(&self) -> u64 {
        self.0.get()
    }
}

impl PublishedWord for u64 {}

/// A published bank contains only initialized words. Safe implementations
/// select ordinary integers or shared cells. Sealed storage writers establish
/// initialization before publication.
pub trait WordPayload: SafeTraceable {
    /// Physical representation for pinned readers.
    type Word: PublishedWord;
    /// Allow whole-bank reads and installations on the mutator thread.
    /// Atomic, immutable and independently shared layouts must leave this off.
    const MUTABLE_BANK: bool = false;
}

/// A dense array can grow, trim and rewrite its private bank.
/// Sequential writes cannot expose mutable spare words.
///
/// ```compile_fail,E0599
/// use otter_gc::heap::SlabWriter;
/// fn leak(w: &mut SlabWriter<'_, std::mem::MaybeUninit<u64>>) {
///     let _ = w.initialized();
/// }
/// ```
pub trait DensePayload: SlabPayload<Slot = u64> {}

/// A sequential writer can skip zeroing. Random access starts with
/// a fully initialized slice.
pub trait SlabSlot: TailSlot {}
impl SlabSlot for u64 {}
impl SlabSlot for MaybeUninit<u64> {}

/// The payload chooses a sealed initializer and supplies the exact capacity.
pub trait SlabPayload: WordPayload<Word = u64> {
    /// Destination for this layout before publication.
    type Slot: SlabSlot;
    /// Source borrowed for the allocation. A source may itself borrow items.
    type Input<'a, 'items: 'a>;

    /// Physical reservation, including any bitmap words.
    fn word_count(&self) -> usize;

    /// Install the published representation after the last possible collection.
    fn initialize_slab<'a, 'items: 'a>(
        &mut self,
        input: Self::Input<'a, 'items>,
        read: InitRead<'_>,
        words: &mut SlabWriter<'_, Self::Slot>,
    );
}

/// Sequential writes must cover every word. Random access is available
/// only for pre-initialized storage.
pub struct SlabWriter<'a, W> {
    remaining: &'a mut [W],
}

impl<W> SlabWriter<'_, W> {
    #[inline(always)]
    fn checked(tail: &mut [W], initialize: impl FnOnce(&mut SlabWriter<'_, W>)) {
        let mut words = SlabWriter { remaining: tail };
        initialize(&mut words);
        assert!(words.remaining.is_empty(), "incomplete slab initialization");
    }
}

impl SlabWriter<'_, MaybeUninit<u64>> {
    /// Append a prefix, stopping at the physical capacity of the cell.
    #[inline]
    pub fn extend(&mut self, source: impl IntoIterator<Item = u64>) {
        let mut used = 0;
        for (slot, bits) in self.remaining.iter_mut().zip(source) {
            slot.write(bits);
            used += 1;
        }
        self.remaining = &mut std::mem::take(&mut self.remaining)[used..];
    }

    /// Append the entire source. A short destination fails before the copy.
    #[inline]
    pub fn copy(&mut self, source: &[u64]) {
        self.remaining
            .split_off_mut(..source.len())
            .expect("short slab destination")
            .write_copy_of_slice(source);
    }

    /// Initialize all remaining capacity with a valid empty slot.
    #[inline]
    pub fn fill(&mut self, value: u64) {
        std::mem::take(&mut self.remaining).fill(MaybeUninit::new(value));
    }
}

impl SlabWriter<'_, u64> {
    /// Take the zeroed reservation for random-access edits.
    #[inline]
    pub fn initialized(&mut self) -> &mut [u64] {
        std::mem::take(&mut self.remaining)
    }
}

struct Slab<'a, 'items: 'a, T: SlabPayload>(T::Input<'a, 'items>);

impl<'a, 'items: 'a, T: SlabPayload> Slab<'a, 'items, T> {
    #[inline(always)]
    fn prepare(value: &T, input: T::Input<'a, 'items>) -> (usize, Self) {
        let bytes = value.word_count().saturating_mul(size_of::<u64>());
        (bytes, Self(input))
    }
}

impl<T: SlabPayload> Initialize<T> for Slab<'_, '_, T> {
    type Slot = T::Slot;
    #[inline(always)]
    fn run(self, body: &mut T, read: InitRead<'_>, tail: &mut [Self::Slot]) {
        SlabWriter::checked(tail, |words| body.initialize_slab(self.0, read, words));
    }
}

/// Consume the exact initialized sequence after allocation admission.
/// Even a misreported iterator length cannot expose an unwritten slot.
struct SharedValues<I>(I);
impl<T: WordPayload<Word = SharedWord>, I: Iterator<Item = u64>> Initialize<T> for SharedValues<I> {
    type Slot = MaybeUninit<u64>;

    #[inline(always)]
    fn run(mut self, _: &mut T, _: InitRead<'_>, slots: &mut [Self::Slot]) {
        for slot in slots {
            slot.write(self.0.next().expect("short shared word source"));
        }
    }
}

impl GcHeap {
    /// Allocate a stationary bank. The source is consumed after collection
    /// and must reload managed inputs from the supplied roots at that time.
    ///
    /// # Errors
    /// As [Self::alloc_old_with_roots], including overflow in the word count.
    #[inline]
    pub fn alloc_old_shared_words<T: WordPayload<Word = SharedWord>>(
        &mut self,
        value: T,
        roots: &mut PendingRoots<'_>,
        words: impl ExactSizeIterator<Item = u64>,
    ) -> Result<Gc<T>, OutOfMemory> {
        const {
            assert!(size_of::<T>().is_multiple_of(align_of::<u64>()));
        }
        let bytes = words.len().saturating_mul(size_of::<u64>());
        self.alloc_old_with_roots_inner(value, true, bytes, roots, SharedValues(words))
    }

    /// Try a nursery placement without collecting or retaining an initializer.
    /// A young birth keeps its tracking site. An old request leaves the
    /// payload untouched for the ordinary rooted allocator.
    ///
    /// # Errors
    /// Return the unmodified pending body when admission fails.
    #[inline]
    pub fn try_alloc_inline_storage_no_collect<'a, 'items: 'a, T: SlabPayload>(
        &mut self,
        value: T,
        placement: SitePlacement,
        plan: T::Input<'a, 'items>,
    ) -> Result<Gc<T>, T> {
        let SitePlacement::Young(site) = placement else {
            return Err(value);
        };
        let (bytes, slab) = Slab::prepare(&value, plan);
        self.try_place_no_collect(value, bytes, site, slab)
    }

    /// Reserve a typed diagnostic body after a heap-cap failure. Charge the
    /// physical cell once and keep the original failure latched.
    ///
    /// # Errors
    /// Returns [OutOfMemory] if the cage cannot supply the complete body.
    #[inline]
    pub fn alloc_diagnostic_inline_storage<'a, 'items: 'a, T: SlabPayload>(
        &mut self,
        value: T,
        plan: T::Input<'a, 'items>,
    ) -> Result<Gc<T>, OutOfMemory> {
        let (bytes, slab) = Slab::prepare(&value, plan);
        self.install_diagnostic(value, bytes, slab)
    }

    /// Publish one old-space slab with exact admission, without reserving
    /// an allocation buffer. Use this for independently charged suffixes.
    ///
    /// # Errors
    /// As [Self::alloc_old_with_roots], including overflow in the word count.
    #[inline]
    pub fn alloc_old_inline_storage<'a, 'items: 'a, T: SlabPayload>(
        &mut self,
        value: T,
        roots: &mut PendingRoots<'_>,
        plan: T::Input<'a, 'items>,
    ) -> Result<Gc<T>, OutOfMemory> {
        let (bytes, slab) = Slab::prepare(&value, plan);
        self.alloc_old_with_roots_inner(value, true, bytes, roots, slab)
    }

    /// Size and fill a slab with one plan. No separate size or unchecked
    /// callback can be substituted after admission.
    ///
    /// # Errors
    /// As [Self::alloc], including overflow in the word count.
    #[inline]
    pub fn alloc_inline_storage_at_site<'a, 'items: 'a, T: SlabPayload>(
        &mut self,
        value: T,
        placement: SitePlacement,
        roots: &mut PendingRoots<'_>,
        plan: T::Input<'a, 'items>,
    ) -> Result<Gc<T>, OutOfMemory> {
        let (bytes, slab) = Slab::prepare(&value, plan);
        self.alloc_trailing_at_site(value, bytes, placement, roots, slab)
    }
}

impl CellCarve<'_> {
    /// Place a slab using the same layout plan without a safepoint.
    #[inline(always)]
    pub fn place_inline_storage<'a, 'items: 'a, T: SlabPayload>(
        &mut self,
        value: T,
        plan: T::Input<'a, 'items>,
    ) -> Gc<T> {
        let (bytes, slab) = Slab::prepare(&value, plan);
        self.place_initialized(value, bytes, 0, slab)
    }
}

#[cfg(test)]
mod tests {
    use super::{MaybeUninit, SlabWriter};
    use std::panic::{AssertUnwindSafe, catch_unwind};

    #[test]
    fn slab_writer_consumes_exactly_one_reservation() {
        let mut words = [MaybeUninit::uninit(); 5];
        SlabWriter::<MaybeUninit<u64>>::checked(&mut words, |writer| {
            writer.extend([1, 2]);
            assert_eq!(writer.remaining.len(), 3);
            // Even a caught overflow must leave the outstanding count intact.
            assert!(catch_unwind(AssertUnwindSafe(|| writer.copy(&[0; 4]))).is_err());
            assert_eq!(writer.remaining.len(), 3);
            writer.copy(&[3, 4]);
            assert_eq!(writer.remaining.len(), 1);
            writer.fill(5);
        });
        SlabWriter::<u64>::checked(&mut [0; 5], |writer| {
            assert_eq!(writer.initialized().len(), 5);
            assert!(writer.initialized().is_empty());
        });
    }

    #[test]
    #[should_panic(expected = "incomplete slab initialization")]
    fn slab_writer_rejects_unwritten_capacity() {
        let mut words = [MaybeUninit::uninit(); 2];
        SlabWriter::<MaybeUninit<u64>>::checked(&mut words, |writer| writer.extend([1]));
    }
}
