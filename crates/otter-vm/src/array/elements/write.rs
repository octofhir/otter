//! Mutate a private dense slab within a single GC write permission.
//!
//! # Contents
//! - [SlabMut::new] binds the fixed header and the allocator's word slice.
//! - Scalar stores return the published representation, including repacking
//!   after the last hole is filled. Appends and moves maintain the dirty range.
//! - Repeated fills choose a representation once and publish one interval.
//! - Widening uses the read decoder for present words before publishing a new representation.
//!
//! # Invariants
//! The caller declares incoming values to the write barrier before lending
//! the slab. No operation allocates or collects. Capacity excludes alignment
//! padding and the numeric bitmap. Tagged conversion retires the bitmap.
//!
//! # See also
//! [super::initialize] builds or grows the storage. [super::read] borrows it.

#![forbid(unsafe_code)]

use super::{DenseElementKind, ElementSlabBody, SlabMut, Value, bitmap};
use std::sync::atomic::Ordering;

impl<'a> SlabMut<'a> {
    #[inline(always)]
    pub(in crate::array) fn new(header: &'a mut ElementSlabBody, storage: &'a mut [u64]) -> Self {
        header.assert_private();
        assert!(
            std::ptr::eq(header.tail.as_ptr(), storage.as_ptr()),
            "mismatched dense storage"
        );
        assert!(header.capacity() <= storage.len(), "short dense storage");
        Self { header, storage }
    }

    #[inline]
    pub(in crate::array) fn kind(&self) -> DenseElementKind {
        self.header.kind()
    }

    #[inline]
    pub(in crate::array) fn capacity(&self) -> usize {
        self.header.capacity()
    }

    #[inline]
    pub(in crate::array) fn len(&self) -> usize {
        self.header.len()
    }

    #[inline]
    pub(in crate::array) fn get(&self, index: usize) -> Option<Value> {
        self.read().get(index)
    }

    /// Widen before moving any slots outside the live prefix. Only publish
    /// a longer prefix once every new slot has a word or a numeric hole bit.
    #[inline]
    pub(in crate::array) fn splice(
        mut self,
        start: usize,
        delete: usize,
        values: &[Value],
        kind: DenseElementKind,
    ) -> DenseElementKind {
        let len = self.len();
        assert!(start <= len && delete <= len - start);
        let retained = len - delete;
        assert!(values.len() <= self.capacity() - retained);
        let new_len = retained + values.len();
        self.widen_for(kind);
        if delete != values.len() {
            let tail = start + delete;
            self.move_within(tail, start + values.len(), len - tail);
        }
        self.set_range(start, values);
        if new_len < len {
            self.truncate(new_len);
        } else {
            self.header.set_len(new_len);
        }
        self.kind()
    }

    #[inline]
    fn words_mut(&mut self) -> &mut [u64] {
        &mut self.storage[..self.header.capacity()]
    }

    #[inline]
    fn numeric_parts_mut(&mut self) -> (&mut [u64], &mut [u64]) {
        debug_assert!(self.kind().reserves_bitmap());
        let capacity = self.capacity();
        let (data, rest) = self.storage.split_at_mut(capacity);
        let bitmap = &mut rest[..ElementSlabBody::bitmap_words_for(capacity)];
        (data, bitmap)
    }

    #[inline]
    pub(super) fn bitmap_mut(&mut self) -> &mut [u64] {
        self.numeric_parts_mut().1
    }

    #[inline]
    fn set_hole_bit(&mut self, index: usize, kind: DenseElementKind) {
        debug_assert!(kind.reserves_bitmap() && kind == self.kind());
        debug_assert!(index < self.capacity());
        let mask = 1_u64 << (index % 64);
        let slot = &mut self.bitmap_mut()[index / 64];
        if *slot & mask == 0 {
            *slot |= mask;
            self.header.hole_count += 1;
            if self.header.hole_count == 1 {
                self.header
                    .kind
                    .store(kind.with_holes() as u8, Ordering::Relaxed);
            }
        }
    }

    #[inline]
    fn clear_hole_bit(&mut self, index: usize, kind: DenseElementKind) -> DenseElementKind {
        debug_assert!(kind.reserves_bitmap() && kind == self.kind());
        debug_assert!(index < self.capacity());
        let mask = 1_u64 << (index % 64);
        let slot = &mut self.bitmap_mut()[index / 64];
        if *slot & mask != 0 {
            *slot &= !mask;
            self.header.hole_count -= 1;
            return self.header.repack_if_full(kind);
        }
        kind
    }

    /// Publish a gap in one operation. Numeric holes only update the bitmap
    /// and header because their initialized payload bits are ignored.
    pub(in crate::array) fn append_holes(&mut self, end: usize) {
        let start = self.len();
        assert!(start < end && end <= self.capacity());
        let kind = self.kind();
        if kind == DenseElementKind::Tagged {
            self.words_mut()[start..end].fill(Value::hole().to_bits());
            self.header.mark_dirty_range(start, end);
        } else {
            bitmap::append_holes(self.bitmap_mut(), start, end);
            self.header.hole_count += (end - start) as u32;
            self.header
                .kind
                .store(kind.with_holes() as u8, Ordering::Relaxed);
        }
        self.header.set_len(end);
    }

    /// Replace a contiguous range that can extend the existing prefix.
    /// Write present words before clearing any bits that protect opaque
    /// holes. Tagged storage records the entire overwrite for the collector.
    pub(in crate::array) fn fill(&mut self, start: usize, end: usize, value: Value) {
        let len = self.len();
        assert!(start <= len && start < end && end <= self.capacity());
        if start == len && value.is_hole() {
            self.append_holes(end);
            return;
        }
        let required = crate::array::dense_kind_for_value(value);
        if start == 0 && end >= len && !value.is_hole() {
            // No old word survives. Pick the monotonic representation
            // directly, avoiding a conversion pass over the discarded data.
            let old = self.kind();
            let next = old.join(required).packed();
            self.words_mut()[..end].fill(next.present_word(value));
            if next == DenseElementKind::Tagged {
                self.header.mark_dirty_range(0, end);
            } else if old.is_holey_numeric() {
                self.bitmap_mut()[..len.div_ceil(64)].fill(0);
            }
            self.header.hole_count = 0;
            // As in convert_to_tagged, publish the representation only
            // after every word visible at the old length is initialized.
            self.header.kind.store(next as u8, Ordering::Release);
            self.header.set_len(end);
            return;
        }
        self.widen_for(required);
        let kind = self.kind();
        let hole = value.is_hole() && kind.reserves_bitmap();
        if !hole {
            let word = kind.present_word(value);
            self.words_mut()[start..end].fill(word);
        }
        if kind == DenseElementKind::Tagged {
            self.header.mark_dirty_range(start, end);
        } else if hole || (kind.is_holey_numeric() && start < len) {
            let removed = bitmap::overwrite(self.bitmap_mut(), start, end, hole);
            self.header.hole_count -= removed;
            if hole {
                self.header.hole_count += (end - start) as u32;
                self.header
                    .kind
                    .store(kind.with_holes() as u8, Ordering::Relaxed);
            }
        }
        self.header.set_len(len.max(end));
    }

    /// A tagged tail can be copied and remembered in one pass. Numeric
    /// mixed input publishes each appended word before a later element can
    /// widen the whole prefix, including the newly written tail.
    pub(in crate::array) fn write_values(&mut self, start: usize, values: &[Value]) {
        let len = self.len();
        assert!(start <= len && values.len() <= self.capacity() - start);
        let end = start + values.len();
        if self.kind() == DenseElementKind::Tagged {
            self.set_range(start, values);
            self.header.set_len(len.max(end));
            return;
        }
        let overlap = values.len().min(len - start);
        self.set_range(start, &values[..overlap]);
        for &value in &values[overlap..] {
            self.append(self.len(), value);
        }
    }

    /// Append a reserved immediate tail. Numeric bitmap bits beyond the
    /// live prefix are clear, including after truncation and slab growth.
    pub(in crate::array) fn append_code_units(&mut self, units: &[u16]) {
        let start = self.len();
        let end = start + units.len();
        assert!(end <= self.capacity());
        let kind = self.kind();
        let tail = &mut self.words_mut()[start..end];
        for (word, &unit) in tail.iter_mut().zip(units) {
            *word = match kind {
                DenseElementKind::PackedInt32 | DenseElementKind::HoleyInt32 => u64::from(unit),
                DenseElementKind::PackedDouble | DenseElementKind::HoleyDouble => {
                    f64::from(unit).to_bits()
                }
                DenseElementKind::Tagged => Value::number_i32(i32::from(unit)).to_bits(),
                DenseElementKind::Empty => unreachable!("reserved slab kind"),
            };
        }
        self.header.set_len(end);
    }

    /// Write one slot, widening numeric storage to tagged in place when the
    /// value is neither a Number nor the internal hole sentinel.
    #[inline]
    pub(in crate::array) fn set(&mut self, index: usize, value: Value) -> DenseElementKind {
        self.store::<false>(index, value)
    }

    /// A reserved append never replaces a hole. The bitmap beyond the
    /// live prefix is clear, so a present value needs no bitmap access.
    #[inline]
    pub(in crate::array) fn append(&mut self, index: usize, value: Value) -> DenseElementKind {
        assert_eq!(index, self.len(), "noncontiguous slab append");
        let kind = self.store::<true>(index, value);
        self.header.len = (index + 1) as u32;
        kind
    }

    #[inline]
    fn store<const APPEND: bool>(&mut self, index: usize, value: Value) -> DenseElementKind {
        assert!(index < self.capacity(), "dense write exceeds slab capacity");
        let mut kind = self.kind();
        if kind.reserves_bitmap() {
            if value.is_hole() {
                self.set_hole_bit(index, kind);
                return kind.with_holes();
            }
            if kind.is_int32()
                && let Some(integer) = value.as_i32()
            {
                self.words_mut()[index] = u64::from(integer as u32);
                if !APPEND && kind.is_holey_numeric() {
                    return self.clear_hole_bit(index, kind);
                }
                return kind;
            }
            if let Some(number) = value.as_f64() {
                if kind.is_int32() {
                    kind = self.widen_int32();
                }
                self.words_mut()[index] = number.to_bits();
                if !APPEND && kind.is_holey_numeric() {
                    return self.clear_hole_bit(index, kind);
                }
                return kind;
            }
            self.convert_to_tagged(kind);
        }
        self.words_mut()[index] = value.to_bits();
        self.header.mark_dirty_range(index, index + 1);
        DenseElementKind::Tagged
    }

    /// Write consecutive tagged values, marking their destination once.
    /// Numeric storage retains `set`'s widening and hole-bitmap semantics.
    /// The caller publishes the live length and records GC write barriers.
    fn set_range(&mut self, start: usize, values: &[Value]) {
        let end = start
            .checked_add(values.len())
            .expect("dense range overflow");
        assert!(end <= self.capacity(), "dense write exceeds slab capacity");
        if self.kind() == DenseElementKind::Tagged {
            for (word, value) in self.words_mut()[start..end].iter_mut().zip(values) {
                *word = value.to_bits();
            }
            self.header.mark_dirty_range(start, end);
        } else {
            for (offset, value) in values.iter().copied().enumerate() {
                self.set(start + offset, value);
            }
        }
    }

    /// Move the `count` slots at `from` to `to`, overlapping or not, leaving
    /// what a `set` of each moved value in order would. Tagged and packed
    /// numeric words move as one block, the tagged destination range marked
    /// dirty; holey numeric storage also moves its hole bits. The caller
    /// owns the live length and any slot the move vacates.
    pub(in crate::array) fn move_within(&mut self, from: usize, to: usize, count: usize) {
        assert!(
            from <= self.len()
                && count <= self.len() - from
                && to <= self.capacity()
                && count <= self.capacity() - to,
            "dense move outside the live source or reserved destination"
        );
        if count == 0 || from == to {
            return;
        }
        // A single overlap-safe move preserves every representation. A
        // numeric hole carries ignored bits, so keep its word opaque.
        self.words_mut().copy_within(from..from + count, to);
        let kind = self.kind();
        if kind == DenseElementKind::Tagged {
            self.header.mark_dirty_range(to, to + count);
        } else if kind.is_holey_numeric() {
            let previous = self.header.hole_count;
            self.header.hole_count =
                bitmap::copy_within(self.bitmap_mut(), previous, from, to, count);
            self.header.repack_if_full(kind);
        }
    }

    /// Remove the suffix `[len, old_len)` and stop tracing/marking it live.
    pub(in crate::array) fn truncate(&mut self, len: usize) {
        let current = self.len();
        if len >= current {
            return;
        }
        let kind = self.kind();
        match kind {
            DenseElementKind::Empty => unreachable!("materialized slab cannot be empty"),
            DenseElementKind::Tagged => {
                self.words_mut()[len..current].fill(Value::undefined().to_bits());
            }
            DenseElementKind::PackedInt32 | DenseElementKind::PackedDouble => {}
            DenseElementKind::HoleyInt32 | DenseElementKind::HoleyDouble => {
                let removed = bitmap::overwrite(self.bitmap_mut(), len, current, false);
                self.header.hole_count -= removed;
            }
        }
        self.header.len = len as u32;
        self.header.repack_if_full(kind);
        self.header.dirty_end = self.header.dirty_end.min(len as u32);
        if self.header.dirty_start >= self.header.dirty_end {
            self.header.dirty_start = u32::MAX;
            self.header.dirty_end = 0;
        }
    }

    /// Convert packed input as one contiguous run. For holey input, only
    /// mixed blocks need per-slot tests. Never read the payload of a hole.
    #[inline]
    fn rewrite_numeric(&mut self, absent: u64, convert: impl Fn(u64) -> u64) {
        let len = self.len();
        let rewrite = |slot: &mut u64| {
            *slot = convert(*slot);
        };
        if self.header.hole_count == 0 {
            self.words_mut()[..len].iter_mut().for_each(rewrite);
            return;
        }
        let (data, bitmap) = self.numeric_parts_mut();
        for (block, words) in data[..len].chunks_mut(64).enumerate() {
            let holes = bitmap[block];
            if holes == 0 {
                words.iter_mut().for_each(rewrite);
            } else if holes == u64::MAX {
                words.fill(absent);
            } else {
                for (index, slot) in words.iter_mut().enumerate() {
                    if holes & (1_u64 << index) == 0 {
                        rewrite(slot);
                    } else {
                        *slot = absent;
                    }
                }
            }
        }
    }

    /// Widen before a structural mutation can move slots beyond the old
    /// live prefix. Packed Int32 uses the same stride as either wider form.
    pub(in crate::array) fn widen_for(&mut self, required: DenseElementKind) {
        let kind = self.kind();
        if required == DenseElementKind::Tagged && kind != DenseElementKind::Tagged {
            self.convert_to_tagged(kind);
        } else if kind.is_int32() && required.is_double() {
            self.widen_int32();
        }
    }

    fn widen_int32(&mut self) -> DenseElementKind {
        debug_assert!(self.kind().is_int32());
        self.rewrite_numeric(0, |word| f64::from(word as i32).to_bits());
        let widened = if self.header.hole_count == 0 {
            DenseElementKind::PackedDouble
        } else {
            DenseElementKind::HoleyDouble
        };
        self.header.kind.store(widened as u8, Ordering::Relaxed);
        widened
    }

    /// Convert every live numeric word to a tagged Number/hole word, then
    /// publish the terminal tagged kind. No allocation or safepoint occurs.
    fn convert_to_tagged(&mut self, kind: DenseElementKind) {
        debug_assert!(kind.reserves_bitmap() && kind == self.kind());
        self.rewrite_numeric(Value::hole().to_bits(), |word| {
            kind.decode_present(word).to_bits()
        });
        self.header.hole_count = 0;
        // Publication is last, released: a tracer, the concurrent marker
        // included, must never see Tagged while any live word it reads still
        // holds raw double bits.
        self.header
            .kind
            .store(DenseElementKind::Tagged as u8, Ordering::Release);
    }
}
