//! GC-owned dense storage for ordinary JavaScript arrays.
//!
//! Numeric arrays keep IEEE-754 payloads unboxed. A side bitmap distinguishes
//! holes from every possible double bit pattern, including NaN and negative
//! zero. Storage widens monotonically to tagged `Value` words when a
//! non-number is written; it never narrows again.
//!
//! # Contents
//! - [`DenseElementKind`] — the JIT-visible storage classification.
//! - [`ElementSlabBody`] — fixed header followed by element words and,
//!   for numeric slabs, a hole bitmap.
//! - Root-aware allocation, including full initialization before publication,
//!   and raw-handle accessors used by `array`.
//! - Address-only rebasing after slot visits, including foreign image restore.
//! - [`alloc_shared_slab`] and [`copy_private_no_collect`] — copy-on-write
//!   boilerplate storage and its non-collecting copy-out.
//! - Scalar and contiguous writes preserve representation and dirty intervals.
//!
//! # Invariants
//! - Every element word is eight bytes for every kind, so numeric-to-tagged
//!   widening is allocation-free and preserves the cached element base.
//! - Packed numeric variants have no holes in the live prefix. Both holey
//!   variants use the bitmap, so no element payload serves as a sentinel.
//! - Large-object slabs initialize their live words and bitmap on allocation.
//!   Reserved words become readable when an append or store publishes them.
//!   Small slabs retain initialized reserve for old-space image capture.
//! - Only `Tagged` slabs trace their live prefix. The kind is published only
//!   after every converted `Value` word has been initialized.
//! - Full tracing visits the complete tagged prefix. Minor remembered-parent
//!   tracing visits a conservative dirty interval and retains any slots whose
//!   targets remain young after relocation. Every write that can introduce or
//!   move a GC edge updates the interval; generated primitive stores need not.
//! - A private slab at the end of the active young buffer can grow in place.
//!   Copying growth and relocation republish the owning array's cached base.
//! - A shared slab is a literal site's boilerplate in old space,
//!   holding only old cells and immediates, and may back many arrays. Every
//!   mutator asserts it is private; an array copies a shared slab out before
//!   its first write. Only two sampling bytes change on a shared slab,
//!   never its representation, data words or bitmap.
//!
//! # See also
//! - [`crate::array::ArrayBody`]
//! - [`crate::value_slab`] — tagged-only storage used by native captures.

use crate::Value;
use otter_gc::heap::RootSlotVisitor;
use otter_gc::raw::SlotVisitor;
use std::sync::atomic::{AtomicU8, Ordering};

#[cfg(test)]
mod remembered_tests;

/// Reserved GC type tag for ordinary-array element slabs.
pub(crate) const ELEMENT_SLAB_BODY_TYPE_TAG: u8 = 0x3f;

/// Physical representation of an ordinary array's dense prefix.
///
/// The discriminants are part of the native JIT contract and are therefore
/// explicit. `Empty` exists only in the array body's cache; a materialized
/// slab always carries one of the numeric or tagged kinds.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DenseElementKind {
    /// No dense slab has been allocated.
    Empty = 0,
    /// Every live slot holds a raw Int32 in its low word.
    PackedInt32 = 1,
    /// Every live element is an unboxed IEEE-754 double.
    PackedDouble = 2,
    /// Live elements are doubles or holes selected by the side bitmap.
    HoleyDouble = 3,
    /// Tagged Values, with the internal hole sentinel for absent properties.
    Tagged = 4,
    /// Raw Int32 words with absent slots selected by the numeric bitmap.
    HoleyInt32 = 5,
}

impl DenseElementKind {
    #[inline]
    pub(crate) const fn from_raw(raw: u8) -> Option<Self> {
        match raw {
            0 => Some(Self::Empty),
            1 => Some(Self::PackedInt32),
            2 => Some(Self::PackedDouble),
            3 => Some(Self::HoleyDouble),
            4 => Some(Self::Tagged),
            5 => Some(Self::HoleyInt32),
            _ => None,
        }
    }

    #[inline]
    const fn reserves_bitmap(self) -> bool {
        matches!(
            self,
            Self::PackedInt32 | Self::HoleyInt32 | Self::PackedDouble | Self::HoleyDouble
        )
    }

    #[inline]
    pub(crate) const fn is_int32(self) -> bool {
        matches!(self, Self::PackedInt32 | Self::HoleyInt32)
    }

    #[inline]
    pub(crate) const fn is_holey_numeric(self) -> bool {
        matches!(self, Self::HoleyInt32 | Self::HoleyDouble)
    }

    #[inline]
    pub(crate) const fn packed(self) -> Self {
        match self {
            Self::HoleyInt32 => Self::PackedInt32,
            Self::HoleyDouble => Self::PackedDouble,
            other => other,
        }
    }

    /// Storage for adding holes to this prefix. A length reservation
    /// with no materialized prefix starts in the number representation.
    pub(super) const fn with_holes(self) -> Self {
        match self {
            Self::PackedInt32 => Self::HoleyInt32,
            Self::Empty | Self::PackedDouble => Self::HoleyDouble,
            other => other,
        }
    }

    /// The representation able to hold both requests. Holes do not force
    /// double payloads; widening payloads does not discard their bitmap.
    pub(crate) const fn join(self, other: Self) -> Self {
        if matches!(self, Self::Tagged) || matches!(other, Self::Tagged) {
            return Self::Tagged;
        }
        if matches!(self, Self::Empty) {
            return other;
        }
        if matches!(other, Self::Empty) {
            return self;
        }
        match (
            self.is_double() || other.is_double(),
            self.is_holey_numeric() || other.is_holey_numeric(),
        ) {
            (false, false) => Self::PackedInt32,
            (false, true) => Self::HoleyInt32,
            (true, false) => Self::PackedDouble,
            (true, true) => Self::HoleyDouble,
        }
    }

    #[inline]
    pub(crate) const fn is_double(self) -> bool {
        matches!(self, Self::PackedDouble | Self::HoleyDouble)
    }
}

/// Handle to one generational element slab.
pub(crate) type ElementSlabHandle = otter_gc::Gc<ElementSlabBody>;

/// Header followed by `capacity` eight-byte element words. A numeric slab
/// reserves its hole bitmap up front so widening never reallocates.
#[repr(C, align(8))]
pub(crate) struct ElementSlabBody {
    capacity: u32,
    len: u32,
    hole_count: u32,
    kind: DenseElementKind,
    /// Nonzero for a literal site's shared, immutable boilerplate slab.
    shared: u8,
    // Bounded interpreter/runtime sample, kept outside the immutable data.
    sampled_shells: AtomicU8,
    sampled_copies: AtomicU8,
    /// Conservative interval of writes not yet proven free of young edges.
    /// Empty is represented by `dirty_start >= dirty_end`. Keeping indices,
    /// rather than slot addresses, also makes copied heap images self-contained.
    dirty_start: u32,
    dirty_end: u32,
}

const _: () = assert!(std::mem::size_of::<ElementSlabBody>() == 24);

pub(crate) const SLAB_CAPACITY_BYTE: usize = std::mem::offset_of!(ElementSlabBody, capacity);
pub(crate) const SLAB_LEN_BYTE: usize = std::mem::offset_of!(ElementSlabBody, len);
pub(crate) const SLAB_HOLE_COUNT_BYTE: usize = std::mem::offset_of!(ElementSlabBody, hole_count);
pub(crate) const SLAB_KIND_BYTE: usize = std::mem::offset_of!(ElementSlabBody, kind);
pub(crate) const SLAB_DIRTY_START_BYTE: usize = std::mem::offset_of!(ElementSlabBody, dirty_start);

/// Signed byte offset of a slab's `u32` capacity from its element base, as
/// generated code locates the hole bitmap that follows the element words.
pub(crate) const CAPACITY_FROM_DATA_BYTE: i32 = std::mem::offset_of!(ElementSlabBody, capacity)
    as i32
    - std::mem::size_of::<ElementSlabBody>() as i32;
/// Signed byte offset of a slab's `u32` hole count from its element base.
pub(crate) const HOLE_COUNT_FROM_DATA_BYTE: i32 = std::mem::offset_of!(ElementSlabBody, hole_count)
    as i32
    - std::mem::size_of::<ElementSlabBody>() as i32;
/// Signed byte offset of a slab's `u32` live length from its element base.
pub(crate) const LENGTH_FROM_DATA_BYTE: i32 = std::mem::offset_of!(ElementSlabBody, len) as i32
    - std::mem::size_of::<ElementSlabBody>() as i32;
/// Signed byte offset of a slab's `u32` dirty interval start from its
/// element base.
pub(crate) const DIRTY_START_FROM_DATA_BYTE: i32 =
    std::mem::offset_of!(ElementSlabBody, dirty_start) as i32
        - std::mem::size_of::<ElementSlabBody>() as i32;
/// Signed byte offset of a slab's `u32` exclusive dirty interval end from its
/// element base.
pub(crate) const DIRTY_END_FROM_DATA_BYTE: i32 = std::mem::offset_of!(ElementSlabBody, dirty_end)
    as i32
    - std::mem::size_of::<ElementSlabBody>() as i32;
/// Signed byte offset of a slab's `GcHeader` from its element base.
pub(crate) const HEADER_FROM_DATA_BYTE: i32 =
    -((std::mem::size_of::<ElementSlabBody>() + std::mem::size_of::<otter_gc::GcHeader>()) as i32);
/// Signed byte offset of a slab's kind byte from its element base.
pub(crate) const KIND_FROM_DATA_BYTE: i32 = std::mem::offset_of!(ElementSlabBody, kind) as i32
    - std::mem::size_of::<ElementSlabBody>() as i32;
const _: () = assert!(std::mem::align_of::<ElementSlabBody>() == 8);

impl ElementSlabBody {
    #[must_use]
    pub(crate) fn new(capacity: usize, kind: DenseElementKind) -> Self {
        assert!(
            kind != DenseElementKind::Empty,
            "materialized slab cannot be empty"
        );
        Self {
            capacity: u32::try_from(capacity).expect("array element capacity exceeds u32"),
            len: 0,
            hole_count: 0,
            kind,
            shared: 0,
            sampled_shells: AtomicU8::new(0),
            sampled_copies: AtomicU8::new(0),
            dirty_start: u32::MAX,
            dirty_end: 0,
        }
    }

    #[must_use]
    pub(crate) fn trailing_bytes(capacity: usize, kind: DenseElementKind) -> usize {
        let data = capacity
            .checked_mul(std::mem::size_of::<u64>())
            .expect("array element storage size overflow");
        if kind.reserves_bitmap() {
            data.checked_add(Self::bitmap_words_for(capacity) * std::mem::size_of::<u64>())
                .expect("array hole bitmap size overflow")
        } else {
            data
        }
    }

    fn is_large(capacity: usize, kind: DenseElementKind) -> bool {
        otter_gc::GcHeap::cell_bytes::<Self>(Self::trailing_bytes(capacity, kind))
            > otter_gc::page::LARGE_OBJECT_THRESHOLD
    }

    #[inline]
    #[must_use]
    pub(crate) const fn capacity(&self) -> usize {
        self.capacity as usize
    }

    #[inline]
    #[must_use]
    pub(crate) const fn len(&self) -> usize {
        self.len as usize
    }

    #[inline]
    #[must_use]
    pub(crate) const fn kind(&self) -> DenseElementKind {
        self.kind
    }

    /// Whether this is a literal site's shared, immutable boilerplate.
    #[inline]
    #[must_use]
    pub(crate) const fn is_shared(&self) -> bool {
        self.shared != 0
    }

    #[inline]
    fn assert_private(&self) {
        assert!(self.shared == 0, "write into a shared element slab");
    }

    #[inline]
    #[must_use]
    pub(crate) fn data_ptr(&self) -> *mut u8 {
        // SAFETY: allocation reserves the trailing storage immediately after
        // this fixed, eight-byte-aligned header.
        unsafe { (self as *const Self as *mut u8).add(std::mem::size_of::<Self>()) }
    }

    #[inline]
    fn values_ptr(&self) -> *mut Value {
        self.data_ptr().cast()
    }

    pub(crate) fn visit_function_ids(&self, visitor: &mut dyn FnMut(u32)) {
        if self.kind != DenseElementKind::Tagged {
            return;
        }
        for index in 0..self.len() {
            // SAFETY: tagged values in the live prefix are initialized before
            // `len` is published.
            crate::code_liveness::visit_value(unsafe { &*self.values_ptr().add(index) }, visitor);
        }
    }

    #[inline]
    fn doubles_ptr(&self) -> *mut f64 {
        self.data_ptr().cast()
    }

    #[inline]
    fn bitmap_ptr(&self) -> *mut u64 {
        debug_assert!(self.kind.reserves_bitmap());
        // SAFETY: numeric allocation reserves `capacity * 8` data bytes before
        // the bitmap and both regions are eight-byte aligned.
        unsafe { self.data_ptr().add(self.capacity() * 8).cast() }
    }

    #[inline]
    const fn bitmap_words_for(capacity: usize) -> usize {
        capacity.div_ceil(64)
    }

    #[inline]
    fn hole_bit(&self, index: usize) -> bool {
        debug_assert!(self.kind.reserves_bitmap());
        debug_assert!(index < self.capacity());
        let word = index / 64;
        let bit = index % 64;
        // SAFETY: `word < ceil(capacity / 64)`.
        unsafe { (*self.bitmap_ptr().add(word) & (1_u64 << bit)) != 0 }
    }

    #[inline]
    fn set_hole_bit(&mut self, index: usize) {
        debug_assert!(self.kind.reserves_bitmap());
        debug_assert!(index < self.capacity());
        let word = index / 64;
        let mask = 1_u64 << (index % 64);
        // SAFETY: `word < ceil(capacity / 64)`.
        let slot = unsafe { &mut *self.bitmap_ptr().add(word) };
        if *slot & mask == 0 {
            *slot |= mask;
            self.hole_count = self.hole_count.saturating_add(1);
        }
        self.kind = self.kind.with_holes();
    }

    #[inline]
    fn clear_hole_bit(&mut self, index: usize) {
        debug_assert!(self.kind.reserves_bitmap());
        debug_assert!(index < self.capacity());
        let word = index / 64;
        let mask = 1_u64 << (index % 64);
        // SAFETY: `word < ceil(capacity / 64)`.
        let slot = unsafe { &mut *self.bitmap_ptr().add(word) };
        if *slot & mask != 0 {
            *slot &= !mask;
            self.hole_count -= 1;
        }
        if self.hole_count == 0 {
            self.kind = self.kind.packed();
        }
    }

    /// Read one initialized slot in its ordinary tagged form.
    #[inline]
    #[must_use]
    pub(crate) fn get(&self, index: usize) -> Option<Value> {
        if index >= self.len() {
            return None;
        }
        Some(match self.kind {
            DenseElementKind::Empty => unreachable!("materialized slab cannot be empty"),
            DenseElementKind::Tagged => {
                // SAFETY: `index < len <= capacity`, and tagged slots in the
                // live prefix are initialized before `len` is published.
                unsafe { *self.values_ptr().add(index) }
            }
            DenseElementKind::PackedInt32 | DenseElementKind::HoleyInt32 => {
                if self.kind.is_holey_numeric() && self.hole_bit(index) {
                    Value::hole()
                } else {
                    // SAFETY: every present integer slot is initialized.
                    Value::number_i32(
                        unsafe { self.data_ptr().cast::<u64>().add(index).read() } as i32
                    )
                }
            }
            DenseElementKind::PackedDouble => {
                // SAFETY: as above, with a raw `f64` word.
                Value::number(crate::number::NumberValue::from_f64(unsafe {
                    *self.doubles_ptr().add(index)
                }))
            }
            DenseElementKind::HoleyDouble => {
                if self.hole_bit(index) {
                    Value::hole()
                } else {
                    // SAFETY: a clear live bitmap bit names an initialized
                    // double word.
                    Value::number(crate::number::NumberValue::from_f64(unsafe {
                        *self.doubles_ptr().add(index)
                    }))
                }
            }
        })
    }

    /// Copy a proved own integer range with FromCharCode's Uint16 conversion.
    pub(super) fn copy_packed_code_units(&self, first: usize, output: &mut [u16]) -> bool {
        if self.kind != DenseElementKind::PackedInt32 || first + output.len() > self.len() {
            return false;
        }
        // SAFETY: the slab's allocated live packed prefix contains one
        // initialized word per Int32, and the caller validated the span.
        let words = unsafe {
            std::slice::from_raw_parts(self.data_ptr().cast::<u64>().add(first), output.len())
        };
        for (unit, &word) in output.iter_mut().zip(words) {
            *unit = word as u16;
        }
        true
    }

    /// Append a reserved immediate tail. Numeric bitmap bits beyond the
    /// live prefix are clear, including after truncation and slab growth.
    pub(super) fn append_code_units(&mut self, units: &[u16]) {
        self.assert_private();
        let start = self.len();
        let end = start + units.len();
        assert!(end <= self.capacity());
        // SAFETY: the exclusive slab borrow owns these reserved tail words.
        // Every word becomes initialized before set_len publishes the tail.
        unsafe {
            match self.kind {
                DenseElementKind::PackedInt32 | DenseElementKind::HoleyInt32 => {
                    let tail = self.data_ptr().cast::<u64>().add(start);
                    for (offset, &unit) in units.iter().enumerate() {
                        tail.add(offset).write(u64::from(unit));
                    }
                }
                DenseElementKind::PackedDouble | DenseElementKind::HoleyDouble => {
                    let tail = self.doubles_ptr().add(start);
                    for (offset, &unit) in units.iter().enumerate() {
                        tail.add(offset).write(f64::from(unit));
                    }
                }
                DenseElementKind::Tagged => {
                    let tail = self.values_ptr().add(start);
                    for (offset, &unit) in units.iter().enumerate() {
                        tail.add(offset).write(Value::number_i32(i32::from(unit)));
                    }
                }
                DenseElementKind::Empty => unreachable!("reserved slab kind"),
            }
        }
        self.set_len(end);
    }

    /// Write one slot, widening numeric storage to tagged in place when the
    /// value is neither a Number nor the internal hole sentinel.
    pub(crate) fn set(&mut self, index: usize, value: Value) {
        self.assert_private();
        assert!(index < self.capacity(), "dense write exceeds slab capacity");
        if self.kind.is_int32() {
            if value.is_hole() {
                self.set_hole_bit(index);
                return;
            }
            if let Some(integer) = value.as_i32() {
                // SAFETY: this slot belongs to the reserved packed prefix.
                unsafe {
                    self.data_ptr()
                        .cast::<u64>()
                        .add(index)
                        .write(u64::from(integer as u32))
                };
                if self.kind.is_holey_numeric() {
                    self.clear_hole_bit(index);
                }
                return;
            }
            self.widen_for(super::dense_kind_for_value(value));
        }
        if self.kind.is_double() {
            if value.is_hole() {
                self.set_hole_bit(index);
                return;
            }
            if let Some(number) = value.as_f64() {
                // SAFETY: `index < capacity`; numeric data words are `f64`.
                unsafe { *self.doubles_ptr().add(index) = number };
                self.clear_hole_bit(index);
                return;
            }
            self.convert_to_tagged();
        }
        debug_assert_eq!(self.kind, DenseElementKind::Tagged);
        // SAFETY: `index < capacity`; tagged data words are `Value`.
        unsafe { *self.values_ptr().add(index) = value };
        self.mark_dirty_range(index, index + 1);
    }

    /// Write consecutive tagged values, marking their destination once.
    /// Numeric storage retains `set`'s widening and hole-bitmap semantics.
    /// The caller publishes the live length and records GC write barriers.
    pub(crate) fn set_range(&mut self, start: usize, values: &[Value]) {
        self.assert_private();
        let end = start
            .checked_add(values.len())
            .expect("dense range overflow");
        assert!(end <= self.capacity(), "dense write exceeds slab capacity");
        if self.kind == DenseElementKind::Tagged {
            // SAFETY: the destination is within the slab's reserved storage.
            // The source slice is borrowed independently of this exclusive
            // slab borrow, so the two ranges cannot overlap.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    values.as_ptr(),
                    self.values_ptr().add(start),
                    values.len(),
                );
            }
            self.mark_dirty_range(start, end);
        } else {
            for (offset, value) in values.iter().copied().enumerate() {
                self.set(start + offset, value);
            }
        }
    }

    /// Account for the `count` leading slots the collector trimmed off this
    /// tagged slab (`GcHeap::trim_cell_start`): the moved header now
    /// precedes what was slot `count`, so capacity, length and the dirty
    /// interval all lose those slots.
    pub(crate) fn drop_trimmed_head(&mut self, count: usize) {
        debug_assert_eq!(self.kind, DenseElementKind::Tagged);
        let count = u32::try_from(count).expect("trimmed slots exceed u32");
        self.capacity -= count;
        self.len -= count;
        if self.dirty_start < self.dirty_end {
            self.dirty_start = self.dirty_start.saturating_sub(count);
            self.dirty_end = self.dirty_end.saturating_sub(count);
            if self.dirty_start >= self.dirty_end {
                self.dirty_start = u32::MAX;
                self.dirty_end = 0;
            }
        }
    }

    /// Move the `count` slots at `from` to `to`, overlapping or not, leaving
    /// what a `set` of each moved value in order would. Tagged and packed
    /// numeric words move as one block, the tagged destination range marked
    /// dirty; holey numeric storage also moves its hole bits. The caller
    /// owns the live length and any slot the move vacates.
    pub(crate) fn move_within(&mut self, from: usize, to: usize, count: usize) {
        self.assert_private();
        assert!(
            from + count <= self.len() && to + count <= self.capacity(),
            "dense move outside the live source or reserved destination"
        );
        if count == 0 || from == to {
            return;
        }
        match self.kind {
            DenseElementKind::Empty => unreachable!("materialized slab cannot be empty"),
            DenseElementKind::Tagged => {
                // SAFETY: both ranges lie inside the reserved tagged words.
                unsafe {
                    std::ptr::copy(
                        self.values_ptr().add(from),
                        self.values_ptr().add(to),
                        count,
                    )
                };
                self.mark_dirty_range(to, to + count);
            }
            DenseElementKind::PackedInt32 | DenseElementKind::PackedDouble => {
                // SAFETY: both ranges lie inside the reserved words.
                unsafe {
                    std::ptr::copy(
                        self.data_ptr().add(from * 8),
                        self.data_ptr().add(to * 8),
                        count * 8,
                    );
                }
            }
            DenseElementKind::HoleyInt32 | DenseElementKind::HoleyDouble => {
                let order: &mut dyn Iterator<Item = usize> = if to < from {
                    &mut (0..count)
                } else {
                    &mut (0..count).rev()
                };
                for offset in order {
                    let source = from + offset;
                    let target = to + offset;
                    if self.hole_bit(source) {
                        if !self.hole_bit(target) {
                            self.set_hole_bit(target);
                        }
                    } else {
                        // SAFETY: the source is present and both indices
                        // lie inside the eight-byte numeric words.
                        unsafe {
                            let data = self.data_ptr().cast::<u64>();
                            data.add(target).write(data.add(source).read());
                        };
                        if self.hole_bit(target) {
                            self.clear_hole_bit(target);
                        }
                    }
                }
            }
        }
    }

    /// Initialize a fresh slab from the source's live prefix. Copy unchanged
    /// storage in bulk, including its live hole bitmap. A representation
    /// change writes each present word once. The spare bitmap is clear so
    /// later appends can publish their slots.
    pub(super) fn initialize_prefix(&mut self, source: Option<&Self>) {
        let len = source.map_or(0, Self::len);
        debug_assert!(self.len() == 0 && len <= self.capacity());
        let mut copied_bitmap_words = 0;
        if let Some(source) = source.filter(|source| source.kind == self.kind) {
            // SAFETY: distinct slabs with space for the source's live prefix.
            unsafe {
                std::ptr::copy_nonoverlapping(source.data_ptr(), self.data_ptr(), len * 8);
                if self.kind.reserves_bitmap() {
                    copied_bitmap_words = Self::bitmap_words_for(len);
                    std::ptr::copy_nonoverlapping(
                        source.bitmap_ptr(),
                        self.bitmap_ptr(),
                        copied_bitmap_words,
                    );
                    self.hole_count = source.hole_count;
                }
            }
            if self.kind == DenseElementKind::Tagged {
                self.mark_dirty_range(0, len);
            }
        } else if let Some(source) = source {
            self.clear_bitmap_suffix(0);
            for index in 0..len {
                self.initialize_slot(index, source.get(index).expect("live source slot"));
            }
            if self.kind.reserves_bitmap() {
                copied_bitmap_words = Self::bitmap_words_for(self.capacity());
            }
        }
        self.clear_bitmap_suffix(copied_bitmap_words);
        self.publish_initialized_prefix(len);
    }

    /// Set up the initialized bitmap, then copy directly into each new slot.
    /// Only the ordinary-page reserve still needs initialization.
    pub(super) fn initialize_spliced(
        &mut self,
        source: Option<&Self>,
        start: usize,
        delete: usize,
        items: &[Value],
    ) {
        debug_assert_eq!(self.len(), 0);
        self.clear_bitmap_suffix(0);
        let len = source.map_or(items.len(), |source| {
            self.initialize_range_from(source, 0..start, 0);
            self.initialize_range_from(source, start + delete..source.len(), start + items.len());
            source.len() - delete + items.len()
        });
        if self.kind == DenseElementKind::Tagged {
            self.set_range(start, items);
        } else {
            for (offset, value) in items.iter().copied().enumerate() {
                self.initialize_slot(start + offset, value);
            }
        }
        self.publish_initialized_prefix(len);
    }

    fn publish_initialized_prefix(&mut self, len: usize) {
        if !Self::is_large(self.capacity(), self.kind) {
            // Ordinary pages can be captured as executable startup images.
            // SAFETY: this fills the unused data words after the live prefix.
            unsafe {
                std::ptr::write_bytes(
                    self.data_ptr().cast::<u64>().add(len),
                    0,
                    self.capacity() - len,
                );
            }
        }
        self.set_len(len);
    }

    /// Keep the existing element words when the young LAB extends this cell.
    /// The bitmap follows the capacity, so move it before its old location
    /// becomes part of the newly initialized element region.
    fn extend_capacity(&mut self, capacity: usize) {
        let previous = self.capacity();
        let data = self.data_ptr().cast::<u64>();
        let live_bitmap = if self.kind.reserves_bitmap() {
            Self::bitmap_words_for(self.len())
        } else {
            0
        };
        if live_bitmap != 0 {
            // SAFETY: both bitmaps fit in the enlarged trailing allocation.
            // They can overlap when capacity grows by only a few words.
            unsafe { std::ptr::copy(data.add(previous), data.add(capacity), live_bitmap) };
        }
        // SAFETY: this fills exactly the new element region of a normal
        // nursery slab. Its bitmap starts at the new capacity.
        unsafe { std::ptr::write_bytes(data.add(previous), 0, capacity - previous) };
        self.capacity = capacity as u32;
        self.clear_bitmap_suffix(live_bitmap);
    }

    /// Fill an exactly sized slab with pre-classified boxed values.
    pub(super) fn initialize_values(&mut self, values: &[Value]) {
        debug_assert_eq!(self.capacity(), values.len());
        self.clear_bitmap_suffix(0);
        if self.kind == DenseElementKind::Tagged {
            self.set_range(0, values);
        } else {
            for (index, value) in values.iter().copied().enumerate() {
                self.initialize_slot(index, value);
            }
        }
        self.set_len(values.len());
    }

    /// Initialize the whole fresh slab with one present value.
    pub(super) fn initialize_repeated(&mut self, value: Value) {
        debug_assert_eq!(self.len(), 0);
        let word = match self.kind {
            DenseElementKind::PackedInt32 => u64::from(value.as_i32().unwrap() as u32),
            DenseElementKind::PackedDouble => value.as_f64().unwrap().to_bits(),
            DenseElementKind::Tagged => value.to_bits(),
            _ => unreachable!("repeated fill requires a present value"),
        };
        let len = self.capacity();
        let data = self.data_ptr().cast::<u64>();
        for index in 0..len {
            // SAFETY: this initializes the reserved element word in place.
            unsafe { data.add(index).write(word) };
        }
        self.clear_bitmap_suffix(0);
        if self.kind == DenseElementKind::Tagged {
            self.mark_dirty_range(0, len);
        }
        self.set_len(len);
    }

    /// Clear the reserved bitmap words after a copied or initialized prefix.
    pub(super) fn clear_bitmap_suffix(&mut self, first: usize) {
        if self.kind.reserves_bitmap() {
            let words = Self::bitmap_words_for(self.capacity());
            // SAFETY: `first` is a word index within the reserved bitmap.
            unsafe { std::ptr::write_bytes(self.bitmap_ptr().add(first), 0, words - first) };
        }
    }

    /// Initialize a data word even for a numeric hole in a copied live prefix.
    fn initialize_slot(&mut self, index: usize, value: Value) {
        if self.kind.reserves_bitmap() && value.is_hole() {
            // SAFETY: this is a slot in the newly allocated prefix.
            unsafe { self.data_ptr().cast::<u64>().add(index).write(0) };
        }
        self.set(index, value);
    }

    /// Mark mutations using element indices, without allocating or retaining
    /// host pointers. Appends leave only the newly written suffix dirty;
    /// disjoint writes conservatively include the intervening slots.
    fn mark_dirty_range(&mut self, start: usize, end: usize) {
        debug_assert!(end <= self.capacity());
        if start < end {
            self.dirty_start = self.dirty_start.min(start as u32);
            self.dirty_end = self.dirty_end.max(end as u32);
        }
    }

    /// Take a fresh private tagged slab's first `len` slots as live, the
    /// caller writing each through [`Self::tagged_slot_ptr`] before the slab
    /// can be observed.
    pub(crate) fn init_tagged_filled(&mut self, len: usize) {
        self.assert_private();
        assert!(self.kind == DenseElementKind::Tagged && len <= self.capacity());
        self.mark_dirty_range(0, len);
        self.len = len as u32;
    }

    /// Fill an empty slab of `source`'s representation with the
    /// `count` live slots of `source` from `start`, none of them a hole, and
    /// publish them: one word copy, no per-slot conversion.
    pub(super) fn copy_hole_free_range(&mut self, source: &Self, start: usize, count: usize) {
        self.assert_private();
        assert!(self.len == 0 && count <= self.capacity() && start + count <= source.len());
        if self.kind.reserves_bitmap() && source.kind.packed() == self.kind.packed() {
            // SAFETY: the admitted range has no holes. The fresh numeric
            // destination bitmap remains completely clear.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    source.data_ptr().add(start * 8),
                    self.data_ptr(),
                    count * 8,
                );
            }
        } else {
            self.initialize_range_from(source, start..start + count, 0);
        }
        self.set_len(count);
    }

    /// Copy a live range into an unpublished, distinct slab without moving
    /// the source twice. A representation change or a holey source retains
    /// the per-slot conversion and exact hole semantics.
    fn initialize_range_from(&mut self, source: &Self, range: std::ops::Range<usize>, to: usize) {
        self.assert_private();
        let count = range.len();
        assert!(range.end <= source.len() && to + count <= self.capacity());
        let same_tagged = source.kind == DenseElementKind::Tagged && self.kind == source.kind;
        let packed_numeric = source.kind.reserves_bitmap()
            && !source.kind.is_holey_numeric()
            && self.kind.packed() == source.kind;
        if same_tagged || packed_numeric {
            // SAFETY: the slabs are distinct, the source range is initialized,
            // and the destination is inside the unpublished slab's capacity.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    source.data_ptr().add(range.start * 8),
                    self.data_ptr().add(to * 8),
                    count * 8,
                );
            }
            if same_tagged {
                self.mark_dirty_range(to, to + count);
            }
        } else {
            for (target, source_index) in (to..).zip(range) {
                self.initialize_slot(target, source.get(source_index).expect("live source"));
            }
        }
    }

    /// Whether the live slots `[start, end)` hold a hole.
    #[must_use]
    pub(crate) fn has_hole_in(&self, start: usize, end: usize) -> bool {
        match self.kind {
            DenseElementKind::Empty => true,
            DenseElementKind::Tagged => self
                .tagged_slice()
                .and_then(|values| values.get(start..end))
                .is_none_or(|values| values.iter().any(|value| value.is_hole())),
            DenseElementKind::PackedInt32 | DenseElementKind::PackedDouble => end > self.len(),
            DenseElementKind::HoleyInt32 | DenseElementKind::HoleyDouble => {
                end > self.len() || (start..end).any(|index| self.hole_bit(index))
            }
        }
    }

    /// The tagged word of slot `index`.
    ///
    /// # Safety
    /// `index` is below the slab's capacity.
    pub(crate) unsafe fn tagged_slot_ptr(&mut self, index: usize) -> *mut Value {
        debug_assert!(index < self.capacity());
        // SAFETY: the caller keeps `index` within the trailing storage.
        unsafe { self.values_ptr().add(index) }
    }

    /// Publish a fully initialized live prefix.
    pub(crate) fn set_len(&mut self, len: usize) {
        self.assert_private();
        assert!(len <= self.capacity());
        self.len = u32::try_from(len).expect("array dense length exceeds u32");
        if self.hole_count == 0 {
            self.kind = self.kind.packed();
        }
    }

    /// Remove the suffix `[len, old_len)` and stop tracing/marking it live.
    pub(crate) fn truncate(&mut self, len: usize) {
        self.assert_private();
        let current = self.len();
        if len >= current {
            return;
        }
        match self.kind {
            DenseElementKind::Empty => unreachable!("materialized slab cannot be empty"),
            DenseElementKind::Tagged => {
                for index in len..current {
                    // SAFETY: the removed slot is inside the initialized prefix.
                    unsafe { *self.values_ptr().add(index) = Value::undefined() };
                }
            }
            DenseElementKind::PackedInt32 | DenseElementKind::PackedDouble => {}
            DenseElementKind::HoleyInt32 | DenseElementKind::HoleyDouble => {
                for index in len..current {
                    self.clear_hole_bit(index);
                }
            }
        }
        self.set_len(len);
        self.dirty_end = self.dirty_end.min(len as u32);
        if self.dirty_start >= self.dirty_end {
            self.dirty_start = u32::MAX;
            self.dirty_end = 0;
        }
    }

    /// Widen before a structural mutation can move slots beyond the old
    /// live prefix. Packed Int32 uses the same stride as either wider form.
    pub(crate) fn widen_for(&mut self, required: DenseElementKind) {
        if required == DenseElementKind::Tagged {
            self.convert_to_tagged();
        } else if self.kind.is_int32() && required.is_double() {
            self.assert_private();
            for index in 0..self.len() {
                if self.kind.is_holey_numeric() && self.hole_bit(index) {
                    continue;
                }
                // SAFETY: each present integer slot becomes one double in
                // place; absent payload words are never read.
                unsafe {
                    let word = self.data_ptr().cast::<u64>().add(index);
                    word.write(f64::from(word.read() as i32).to_bits());
                }
            }
            self.kind = if self.hole_count == 0 {
                DenseElementKind::PackedDouble
            } else {
                DenseElementKind::HoleyDouble
            };
        }
    }

    /// Convert every live numeric word to a tagged Number/hole word, then
    /// publish the terminal tagged kind. No allocation or safepoint occurs.
    pub(crate) fn convert_to_tagged(&mut self) {
        if self.kind == DenseElementKind::Tagged {
            return;
        }
        self.assert_private();
        for index in 0..self.len() {
            let value = self.get(index).expect("live numeric prefix");
            // SAFETY: every representation uses the same eight-byte data word.
            unsafe { *self.values_ptr().add(index) = value };
        }
        self.hole_count = 0;
        // Publication is last, released: a tracer, the concurrent marker
        // included, must never see Tagged while any live word it reads still
        // holds raw double bits.
        // SAFETY: the one-byte kind has always been naturally aligned and
        // Tagged is the last representation this slab can publish.
        unsafe {
            std::sync::atomic::AtomicU8::from_ptr((&raw mut self.kind).cast()).store(
                DenseElementKind::Tagged as u8,
                std::sync::atomic::Ordering::Release,
            );
        }
    }

    #[must_use]
    pub(crate) fn values_vec(&self) -> Vec<Value> {
        (0..self.len())
            .map(|index| self.get(index).expect("live dense slot"))
            .collect()
    }

    #[must_use]
    pub(crate) fn tagged_slice(&self) -> Option<&[Value]> {
        (self.kind == DenseElementKind::Tagged).then(|| {
            // SAFETY: the complete tagged live prefix is initialized.
            unsafe { std::slice::from_raw_parts(self.values_ptr().cast_const(), self.len()) }
        })
    }

    #[must_use]
    pub(crate) fn tagged_slice_mut(&mut self) -> Option<&mut [Value]> {
        if self.kind != DenseElementKind::Tagged {
            return None;
        }
        self.assert_private();
        // A slice caller can rewrite any slot, including by swapping existing
        // young edges. Publish the complete interval before exposing it.
        self.mark_dirty_range(0, self.len());
        // SAFETY: the complete tagged live prefix is initialized and the
        // exclusive body borrow rules out another array mutation.
        Some(unsafe { std::slice::from_raw_parts_mut(self.values_ptr(), self.len()) })
    }
}

/// Extend a private slab with unchanged representation without moving it.
pub(super) fn try_extend_young_slab(
    heap: &mut otter_gc::GcHeap,
    slab: ElementSlabHandle,
    capacity: usize,
    kind: DenseElementKind,
) -> bool {
    if slab.is_null() || is_shared(slab) {
        return false;
    }
    let trailing = ElementSlabBody::trailing_bytes(capacity, kind);
    // SAFETY: callers request a larger capacity of the live slab's current
    // representation. The cursor owns the whole enlarged tail before the
    // infallible initializer updates it. No pointer into the tail escapes.
    unsafe { heap.try_extend_young_lab_tail(slab, trailing, |body| body.extend_capacity(capacity)) }
}

impl otter_gc::SafeTraceable for ElementSlabBody {
    const TYPE_TAG: u8 = ELEMENT_SLAB_BODY_TYPE_TAG;

    /// Every live tagged slot. An old slab — one a scavenge just promoted —
    /// marks each slot still holding a young child dirty: the remembered
    /// re-trace reads only the dirty interval, and a slab initialized while
    /// young carries none, so a child that stays young past the promotion
    /// (one a root already copied) would otherwise never be updated again.
    fn trace_slots_safe(&mut self, visitor: &mut SlotVisitor<'_>) {
        if self.kind != DenseElementKind::Tagged {
            return;
        }
        // SAFETY: a traced body sits one GC header past its cell's start.
        let old = unsafe {
            !(*(std::ptr::from_mut(self).cast::<u8>())
                .sub(std::mem::size_of::<otter_gc::GcHeader>())
                .cast::<otter_gc::GcHeader>())
            .is_young()
        };
        for index in 0..self.len() {
            // SAFETY: the physical tagged interval is initialized and lives in this
            // GC cell, so the collector may rewrite each slot in place.
            let value = unsafe { &mut *self.values_ptr().add(index) };
            value.trace_value_slot_mut(visitor);
            if old
                && let Some(raw) = value.as_raw_gc()
                // SAFETY: the visitor has returned a current, live cell offset.
                && unsafe { (*raw.as_header_ptr()).is_young() }
            {
                self.mark_dirty_range(index, index + 1);
            }
        }
    }

    const CONCURRENT_MARKING: bool = true;

    /// Read the published kind before its payload. The conversion's
    /// release publishes a tagged slab only after its words were boxed.
    unsafe fn trace_concurrent_snapshot(
        this: *const Self,
        visit: &mut otter_gc::raw::ConcurrentSlotVisitor<'_>,
    ) -> bool {
        use std::sync::atomic::{AtomicU8, AtomicU32, Ordering};
        // SAFETY: the kind and length are live fields read at their
        // natural widths. Capacity is fixed and bounds the trailing words.
        unsafe {
            let kind = AtomicU8::from_ptr((&raw const (*this).kind).cast_mut().cast())
                .load(Ordering::Acquire);
            if kind != DenseElementKind::Tagged as u8 {
                return true;
            }
            let len = AtomicU32::from_ptr((&raw const (*this).len).cast_mut())
                .load(Ordering::Relaxed) as usize;
            let slots = this.add(1).cast::<Value>();
            let capacity = (&raw const (*this).capacity).read() as usize;
            for index in 0..len.min(capacity) {
                Value::trace_concurrent_slot(slots.add(index), visit);
            }
        }
        true
    }

    fn trace_pending_slots_safe(&mut self, _visitor: &mut SlotVisitor<'_>) {
        // A stack-resident header has no trailing storage. Callers root pending
        // source values explicitly until they have been copied into the slab.
    }

    fn trace_remembered_slots_safe(&mut self, visitor: &mut SlotVisitor<'_>) {
        let start = std::mem::replace(&mut self.dirty_start, u32::MAX).min(self.len);
        let end = std::mem::replace(&mut self.dirty_end, 0).min(self.len);
        if self.kind != DenseElementKind::Tagged {
            return;
        }
        for index in start..end {
            // SAFETY: the interval is clipped to the initialized tagged prefix.
            let value = unsafe { &mut *self.values_ptr().add(index as usize) };
            value.trace_value_slot_mut(visitor);
            // The root walk precedes remembered parents. A child it already
            // copied to young to-space will stay young on this visit, so its
            // slot must remain dirty even though this pass rewrote it.
            if let Some(raw) = value.as_raw_gc()
                // SAFETY: the visitor has returned a current, live cell offset.
                && unsafe { (*raw.as_header_ptr()).is_young() }
            {
                self.mark_dirty_range(index as usize, index as usize + 1);
            }
        }
    }
}

/// Decode a live slab handle without borrowing the heap.
#[must_use]
pub(crate) fn body_of(slab: ElementSlabHandle) -> Option<*mut ElementSlabBody> {
    if slab.is_null() {
        return None;
    }
    let header = slab.as_header_ptr();
    // SAFETY: a non-null handle names a live slab payload one GC header past
    // the cell start.
    Some(unsafe {
        header
            .cast::<u8>()
            .add(std::mem::size_of::<otter_gc::GcHeader>())
            .cast::<ElementSlabBody>()
    })
}

/// Record one tagged element store generated code made directly: the slab
/// whose data base is `data` marks slot `index` dirty and is remembered for
/// `child`, exactly as [`ElementSlabBody::write`] and the array's barrier would
/// have.
///
/// # Safety
/// `data` is the data base of a live tagged slab and `index` is below its
/// capacity.
pub(crate) unsafe fn record_generated_write(
    heap: &mut otter_gc::GcHeap,
    data: *mut u8,
    index: usize,
    child: &Value,
) {
    // SAFETY: forwarded from the contract; the data base sits one fixed
    // header past the slab payload, which sits one GC header past the cell.
    unsafe {
        let body = data
            .sub(std::mem::size_of::<ElementSlabBody>())
            .cast::<ElementSlabBody>();
        (*body).assert_private();
        (*body).mark_dirty_range(index, index + 1);
        let header = body
            .cast::<u8>()
            .sub(std::mem::size_of::<otter_gc::GcHeader>())
            .cast::<otter_gc::GcHeader>();
        heap.record_write_at(header, child);
    }
}

/// Rebase an array cache after its slab slot has been visited. Verification
/// can visit an unreferenced old body whose child is stale, so this must form
/// neither a payload reference nor a metadata read. Recompute even when the
/// compressed offset is unchanged: a foreign image can have another cage base.
#[must_use]
pub(super) fn traced_data_base(slab: ElementSlabHandle) -> *mut u8 {
    if slab.is_null() {
        return std::ptr::null_mut();
    }
    slab.as_header_ptr().cast::<u8>().wrapping_add(
        std::mem::size_of::<otter_gc::GcHeader>() + std::mem::size_of::<ElementSlabBody>(),
    )
}

#[must_use]
pub(crate) fn data_base(slab: ElementSlabHandle) -> *mut u8 {
    body_of(slab).map_or(std::ptr::null_mut(), |body| {
        // SAFETY: `body_of` returned a live payload.
        unsafe { (*body).data_ptr() }
    })
}

#[must_use]
pub(crate) fn capacity_of(slab: ElementSlabHandle) -> usize {
    body_of(slab).map_or(0, |body| {
        // SAFETY: `body_of` returned a live payload.
        unsafe { (*body).capacity() }
    })
}

/// Live length of `slab`; zero for a null handle.
#[must_use]
pub(crate) fn len_of_live(slab: ElementSlabHandle) -> usize {
    body_of(slab).map_or(0, |body| {
        // SAFETY: `body_of` returned a live payload.
        unsafe { (*body).len() }
    })
}

#[must_use]
#[cfg(any(debug_assertions, test))]
pub(crate) fn len_of(slab: ElementSlabHandle) -> usize {
    body_of(slab).map_or(0, |body| {
        // SAFETY: `body_of` returned a live payload.
        unsafe { (*body).len() }
    })
}

/// Whether `slab` is a shared boilerplate; false for a null handle.
#[must_use]
pub(crate) fn is_shared(slab: ElementSlabHandle) -> bool {
    body_of(slab).is_some_and(|body| {
        // SAFETY: `body_of` returned a live payload.
        unsafe { (*body).is_shared() }
    })
}

#[must_use]
pub(crate) fn kind_of(slab: ElementSlabHandle) -> DenseElementKind {
    body_of(slab).map_or(DenseElementKind::Empty, |body| {
        // SAFETY: `body_of` returned a live payload.
        unsafe { (*body).kind() }
    })
}

/// Allocate an empty slab. The caller initializes words and then
/// publishes its live length without another allocation.
#[cfg(test)]
pub(crate) fn alloc_element_slab(
    heap: &mut otter_gc::GcHeap,
    capacity: usize,
    kind: DenseElementKind,
    placement: otter_gc::SitePlacement,
    external_visit: &mut RootSlotVisitor<'_>,
) -> Result<ElementSlabHandle, otter_gc::OutOfMemory> {
    debug_assert!(capacity != 0);
    if !ElementSlabBody::is_large(capacity, kind) {
        return heap.alloc_trailing_at_site_with_roots_initialized(
            ElementSlabBody::new(capacity, kind),
            ElementSlabBody::trailing_bytes(capacity, kind),
            placement,
            external_visit,
            |_| {},
        );
    }
    // SAFETY: there are no live elements to read. The initialized bitmap
    // lets later writes publish element words without reading the reserve.
    // Large-object pages are never part of a captured old-space image.
    unsafe {
        alloc_initialized_slab(heap, capacity, kind, placement, external_visit, |slab| {
            slab.clear_bitmap_suffix(0);
        })
    }
}

/// Allocate and fill a dense slab before the collector records its edges.
///
/// # Safety
/// `initialize` must write every readable slot and all bitmap words before
/// returning. If it reads inputs, they must survive a moving GC.
pub(super) unsafe fn alloc_initialized_slab(
    heap: &mut otter_gc::GcHeap,
    capacity: usize,
    kind: DenseElementKind,
    placement: otter_gc::SitePlacement,
    external_visit: &mut RootSlotVisitor<'_>,
    initialize: impl FnOnce(&mut ElementSlabBody),
) -> Result<ElementSlabHandle, otter_gc::OutOfMemory> {
    debug_assert!(capacity != 0);
    // SAFETY: the initializer contract is forwarded from the caller.
    unsafe {
        heap.alloc_unzeroed_trailing_at_site_with_roots(
            ElementSlabBody::new(capacity, kind),
            ElementSlabBody::trailing_bytes(capacity, kind),
            placement,
            external_visit,
            initialize,
        )
    }
}

/// Allocate a literal site's shared boilerplate slab holding `values`, in
/// old space. Every cell among `values` must already be old, so the slab
/// never holds a young edge and is never written again.
pub(crate) fn alloc_shared_slab(
    heap: &mut otter_gc::GcHeap,
    values: &[Value],
    kind: DenseElementKind,
    external_visit: &mut RootSlotVisitor<'_>,
) -> Result<ElementSlabHandle, otter_gc::OutOfMemory> {
    debug_assert!(values.iter().all(|value| {
        value.as_raw_gc().is_none_or(|raw| {
            // SAFETY: a value's cell offset names a live header.
            unsafe { !(*raw.as_header_ptr()).is_young() }
        })
    }));
    // SAFETY: every source cell is old and rooted by the caller; initialization
    // fills the exact capacity before publishing the immutable slab.
    unsafe {
        alloc_initialized_slab(
            heap,
            values.len(),
            kind,
            otter_gc::SitePlacement::Old,
            external_visit,
            |body| {
                body.initialize_values(values);
                body.dirty_start = u32::MAX;
                body.dirty_end = 0;
                body.shared = 1;
            },
        )
    }
}

// At most 64 bytes of numeric payload. Sample two shells and stop if
// either remains shared when the third is created. Allocation is the sole
// writer. A concurrent bake can observe either policy because both preserve
// the same element layout, contents and independent array identity.
const COPY_SAMPLE: u8 = 2;

impl ElementSlabBody {
    fn sampleable(&self) -> bool {
        self.shared != 0
            && self.len <= 8
            && matches!(
                self.kind,
                DenseElementKind::PackedInt32 | DenseElementKind::PackedDouble
            )
    }

    pub(super) fn note_private_copy(&self) {
        let shells = self.sampled_shells.load(Ordering::Relaxed);
        let copies = self.sampled_copies.load(Ordering::Relaxed);
        if shells <= COPY_SAMPLE && copies < shells {
            self.sampled_copies.store(copies + 1, Ordering::Relaxed);
        }
    }

    pub(super) fn sample_shell(&self) -> bool {
        if !self.sampleable() {
            return false;
        }
        if self.prefers_private() {
            return true;
        }
        let shells = self.sampled_shells.load(Ordering::Relaxed);
        if shells <= COPY_SAMPLE {
            self.sampled_shells.store(shells + 1, Ordering::Relaxed);
        }
        false
    }

    pub(crate) fn prefers_private(&self) -> bool {
        self.sampled_copies.load(Ordering::Relaxed) == COPY_SAMPLE && self.sampleable()
    }
}

/// A private copy of the shared slab `source`, with its kind, holes and live
/// prefix and exactly that much capacity: young when the nursery has room,
/// else old for a required copy. A speculative copy can miss without
/// consuming old space. Neither path collects.
pub(crate) fn copy_private_no_collect(
    heap: &mut otter_gc::GcHeap,
    source: ElementSlabHandle,
    required: bool,
) -> Result<Option<ElementSlabHandle>, otter_gc::OutOfMemory> {
    let source = body_of(source).expect("shared slab");
    // SAFETY: the shared slab is old and immutable; nothing collects below.
    let (len, kind, hole_count) =
        unsafe { ((*source).len(), (*source).kind(), (*source).hole_count) };
    debug_assert!(len != 0);
    let copy = |body: &mut ElementSlabBody| {
        // SAFETY: the copy reserves `len` element words and, when numeric,
        // a bitmap of the same word count as the source's, which has
        // capacity `len` as well.
        unsafe {
            std::ptr::copy_nonoverlapping((*source).data_ptr(), body.data_ptr(), len * 8);
            if kind.reserves_bitmap() {
                std::ptr::copy_nonoverlapping(
                    (*source).bitmap_ptr(),
                    body.bitmap_ptr(),
                    ElementSlabBody::bitmap_words_for(len),
                );
            }
        }
        body.len = len as u32;
        body.hole_count = hole_count;
    };
    let fresh = || ElementSlabBody::new(len, kind);
    let trailing = ElementSlabBody::trailing_bytes(len, kind);
    match heap.try_alloc_trailing_no_collect_or_return(fresh(), trailing, copy) {
        Ok(slab) => Ok(Some(slab)),
        Err(_) if required => heap
            .alloc_old_trailing_no_collect(fresh(), trailing, copy)
            .map(Some),
        Err(_) => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Interpreter;

    #[test]
    fn eager_copies_need_two_observed_writes_to_a_small_packed_literal() {
        use DenseElementKind::*;
        for (kind, len, eligible) in [
            (PackedInt32, 1, true),
            (PackedDouble, 8, true),
            (PackedInt32, 9, false),
            (HoleyDouble, 3, false),
            (Tagged, 3, false),
        ] {
            for copies in 0..=2 {
                let mut slab = ElementSlabBody::new(len, kind);
                slab.len = len as u32;
                slab.shared = 1;
                for i in 0..2 {
                    assert!(!slab.sample_shell());
                    if i < copies {
                        slab.note_private_copy();
                    }
                }
                for _ in 0..300 {
                    assert_eq!(slab.sample_shell(), eligible && copies == 2);
                    slab.note_private_copy();
                }
            }
        }
    }

    #[test]
    fn holes_do_not_alias_nan_or_negative_zero() {
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        let slab = alloc_element_slab(
            interp.gc_heap_mut(),
            4,
            DenseElementKind::HoleyDouble,
            otter_gc::SitePlacement::Young(0),
            &mut |_| {},
        )
        .expect("slab");
        let body = body_of(slab).expect("body");
        // SAFETY: fresh slab is exclusively owned by this test.
        unsafe {
            (*body).set(0, Value::number_f64(f64::NAN));
            (*body).set(1, Value::number_f64(-0.0));
            (*body).set(2, Value::hole());
            (*body).set(3, Value::number_i32(7));
            (*body).set_len(4);
            assert!((*body).get(0).expect("NaN").as_f64().unwrap().is_nan());
            assert!(
                (*body)
                    .get(1)
                    .expect("-0")
                    .as_f64()
                    .unwrap()
                    .is_sign_negative()
            );
            assert!((*body).get(2).expect("hole").is_hole());
            assert_eq!((*body).get(3).expect("seven").as_f64(), Some(7.0));
            assert_eq!((*body).kind(), DenseElementKind::HoleyDouble);
        }
    }

    #[test]
    fn filling_last_hole_promotes_to_packed_and_non_number_widens() {
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        let slab = alloc_element_slab(
            interp.gc_heap_mut(),
            2,
            DenseElementKind::HoleyDouble,
            otter_gc::SitePlacement::Young(0),
            &mut |_| {},
        )
        .expect("slab");
        let body = body_of(slab).expect("body");
        // SAFETY: fresh slab is exclusively owned by this test.
        unsafe {
            (*body).set(0, Value::hole());
            (*body).set(1, Value::number_i32(2));
            (*body).set_len(2);
            assert_eq!((*body).kind(), DenseElementKind::HoleyDouble);
            (*body).set(0, Value::number_i32(1));
            assert_eq!((*body).kind(), DenseElementKind::PackedDouble);
            (*body).set(1, Value::boolean(true));
            assert_eq!((*body).kind(), DenseElementKind::Tagged);
            assert_eq!((*body).get(0).and_then(Value::as_f64), Some(1.0));
            assert_eq!((*body).get(1), Some(Value::boolean(true)));
        }
    }

    #[test]
    fn widened_slab_traces_a_cell_through_full_collection() {
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        let array = interp
            .array_from_elements_host_rooted(
                [1.25, 2.5, 3.75].map(Value::number_f64),
                &mut [],
                &mut [],
            )
            .expect("numeric array");
        let root = interp.persistent_root_insert(Value::array(array));
        let mut child = interp
            .alloc_host_object_with_roots(&mut [], &mut [])
            .expect("child object");
        assert!(
            crate::object::define_own_property_in_place(
                &mut child,
                interp.gc_heap_mut(),
                "marker",
                crate::object::PropertyDescriptor::data(Value::number_i32(73), true, true, true)
            )
            .expect("fixture property allocation")
        );

        let array = interp
            .persistent_root_get(root)
            .and_then(Value::as_array)
            .expect("rooted array");
        crate::array::set(array, interp.gc_heap_mut(), 1, Value::object(child))
            .expect("widen array");
        assert_eq!(
            crate::array::dense_element_kind(array, interp.gc_heap()),
            DenseElementKind::Tagged
        );

        interp.force_gc().expect("full collection");
        let array = interp
            .persistent_root_get(root)
            .and_then(Value::as_array)
            .expect("rooted array after collection");
        let child = crate::array::get(array, interp.gc_heap(), 1)
            .as_object()
            .expect("traced child");
        assert_eq!(
            crate::object::get(child, interp.gc_heap(), "marker").and_then(Value::as_i32),
            Some(73)
        );
    }
}
