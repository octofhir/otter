//! Initialize inline words in the final, unpublished allocation.
//!
//! # Contents
//! - [GcHeap::alloc_inline_units] lends zeroed slices for segmented writes.
//! - [Initialize] receives the resident body and the exact unpublished tail.
//! - [NoInit] accepts a complete fixed value without further writes.
//! - [GcHeap::try_alloc_inline_words_no_collect] declines before consuming any input.
//! - [GcHeap::alloc_inline_words] fills a bounded sequence without zeroing it first.
//!
//! # Invariants
//! The allocator owns alignment padding. The writer only receives the exact
//! requested tail. A short source unwinds through the same rollback guard as
//! a failed body initializer. No pointer is recovered from a body reference.
//!
//! # See also
//! [super::initialize] controls placement and publication.

#![forbid(unsafe_code)]

use super::{GcHeap, InitRead, PendingRoots, SitePlacement};
use crate::{Gc, OutOfMemory, SafeTraceable};
use std::mem::MaybeUninit;

pub(super) struct NoInit;

impl<T> Initialize<T> for NoInit {
    type Slot = u8;
    #[inline(always)]
    fn run(self, _: &mut T, _: InitRead<'_>, _: &mut [u8]) {}
}

pub(crate) trait Initialize<T> {
    type Slot: super::TailSlot;
    fn run(self, body: &mut T, read: InitRead<'_>, tail: &mut [Self::Slot]);
}

impl<T, F: FnOnce(&mut T, InitRead<'_>)> Initialize<T> for F {
    type Slot = u8;
    #[inline(always)]
    fn run(self, body: &mut T, read: InitRead<'_>, _: &mut [u8]) {
        self(body, read);
    }
}

mod private {
    pub trait Sealed {}
    impl Sealed for u8 {}
    impl Sealed for u16 {}
    impl Sealed for u32 {}
}

/// Native scalar stored directly in a sequential tail.
pub trait InlineWord: private::Sealed + Copy + Default {}
impl InlineWord for u8 {}
impl InlineWord for u16 {}
impl InlineWord for u32 {}

struct Words<I> {
    source: I,
    bytes: usize,
}

impl<I: Iterator<Item = W>, W: InlineWord> Words<I> {
    #[inline(always)]
    fn new<T>(source: I, count: usize) -> Self {
        const {
            assert!(size_of::<T>().is_multiple_of(align_of::<W>()));
        }
        Self {
            source,
            bytes: count.saturating_mul(size_of::<W>()),
        }
    }
}

impl<T, W: InlineWord, I: Iterator<Item = W>> Initialize<T> for Words<I> {
    type Slot = MaybeUninit<W>;
    #[inline(always)]
    fn run(mut self, _: &mut T, _: InitRead<'_>, tail: &mut [Self::Slot]) {
        for slot in tail {
            slot.write(self.source.next().expect("short inline word source"));
        }
    }
}

struct Units<W, F>(F, std::marker::PhantomData<W>);

impl<T, W: InlineWord, F: FnOnce(&mut [W], InitRead<'_>)> Initialize<T> for Units<W, F> {
    type Slot = W;
    #[inline(always)]
    fn run(self, _: &mut T, read: InitRead<'_>, tail: &mut [W]) {
        (self.0)(tail, read);
    }
}

impl GcHeap {
    /// Lend the exact zeroed tail for segmented writes after roots are updated.
    ///
    /// # Errors
    /// Returns an allocation error if the cell cannot be reserved.
    #[inline]
    pub fn alloc_inline_units<T: SafeTraceable, W: InlineWord>(
        &mut self,
        value: T,
        count: usize,
        placement: SitePlacement,
        roots: &mut PendingRoots<'_>,
        fill: impl FnOnce(&mut [W], InitRead<'_>),
    ) -> Result<Gc<T>, OutOfMemory> {
        const {
            assert!(size_of::<T>().is_multiple_of(align_of::<W>()));
        }
        self.alloc_trailing_at_site(
            value,
            count.saturating_mul(size_of::<W>()),
            placement,
            roots,
            Units::<W, _>(fill, std::marker::PhantomData),
        )
    }

    /// Place exactly `count` native words after the fixed body. The source
    /// is consumed only after admission and before publication.
    ///
    /// # Panics
    /// A short iterator aborts initialization. Excess words are never polled.
    ///
    /// # Errors
    /// As [Self::alloc], including overflow of the requested byte count.
    #[inline]
    pub fn alloc_inline_words<T: SafeTraceable, W: InlineWord>(
        &mut self,
        value: T,
        count: usize,
        placement: SitePlacement,
        roots: &mut PendingRoots<'_>,
        words: impl Iterator<Item = W>,
    ) -> Result<Gc<T>, OutOfMemory> {
        let words = Words::new::<T>(words, count);
        self.alloc_trailing_at_site(value, words.bytes, placement, roots, words)
    }

    /// Initialize a nursery tail only if the complete cell fits without collection.
    /// The source remains untouched on refusal.
    ///
    /// # Panics
    /// The source must yield its declared length.
    #[inline]
    pub fn try_alloc_inline_words_no_collect<T: SafeTraceable, W: InlineWord>(
        &mut self,
        value: T,
        placement: SitePlacement,
        words: impl ExactSizeIterator<Item = W>,
    ) -> Option<Gc<T>> {
        let SitePlacement::Young(site) = placement else {
            return None;
        };
        let count = words.len();
        let words = Words::new::<T>(words, count);
        self.try_place_no_collect(value, words.bytes, site, words)
            .ok()
    }

    /// Fill a diagnostic old cell without collecting, even when over budget.
    /// As in [Self::alloc_inline_words], a short iterator aborts publication.
    ///
    /// # Errors
    /// As [Self::alloc_old_diagnostic].
    #[inline]
    pub fn alloc_old_diagnostic_inline_words<T: SafeTraceable, W: InlineWord>(
        &mut self,
        value: T,
        count: usize,
        words: impl Iterator<Item = W>,
    ) -> Result<Gc<T>, OutOfMemory> {
        let words = Words::new::<T>(words, count);
        self.install_diagnostic(value, words.bytes, words)
    }
}

impl super::CellCarve<'_> {
    /// Place an inline sequence within the remaining group budget.
    /// A short iterator, unknown type or insufficient space panics before
    /// advancing the group's published cursor.
    #[inline(always)]
    pub fn place_inline_words<T: SafeTraceable, W: InlineWord>(
        &mut self,
        value: T,
        count: usize,
        words: impl Iterator<Item = W>,
    ) -> Gc<T> {
        let words = Words::new::<T>(words, count);
        self.place_initialized(value, words.bytes, 0, words)
    }
}
