//! Decode a dense prefix under one stable borrow of its representation.
//!
//! # Contents
//! - [SlabRead::with_local] reloads a source root after collecting admission.
//! - [SlabRead::with_pin] obtains both parts from the same allocation.
//! - [SlabRead::get] checks one live index and its hole bit before decoding.
//! - [SlabRead::live_words] rejects out-of-bounds ranges and numeric holes.
//! - [SlabRead::write_image_tail] saves present words and live bitmap blocks.
//! - [SlabRead::copy_range_to] copies or widens one range into a pending slab.
//! - [SlabRead::last_present] finds a shrink blocker without decoding numbers.
//! - [SlabRead::present_indices] enumerates numeric keys from the bitmap.
//!
//! # Invariants
//! A view never exposes spare capacity or aligned padding. The representation,
//! live words and bitmap belong to the same cell. Only present words may
//! be decoded. Bulk copies retain opaque hole payloads.
//!
//! # See also
//! [super::initialize] writes a replacement while the source remains pinned.

#![forbid(unsafe_code)]

use super::{DenseElementKind, ElementSlabBody, SlabMut, Value, bitmap};

pub(crate) struct SlabRead<'a> {
    kind: DenseElementKind,
    data: &'a [u64],
    bitmap: &'a [u64],
    holes: u32,
    shared: bool,
}

impl SlabRead<'_> {
    #[inline(always)]
    pub(in crate::array) fn with_local<R>(
        read: &otter_gc::InitRead<'_>,
        source: &otter_gc::Local<'_, ElementSlabBody>,
        visit: impl FnOnce(&SlabRead<'_>) -> R,
    ) -> R {
        Self::with_pin(read.borrow_local(source), visit)
    }

    #[inline(always)]
    pub(in crate::array) fn with_pin<R>(
        source: otter_gc::GcRef<'_, ElementSlabBody>,
        visit: impl FnOnce(&SlabRead<'_>) -> R,
    ) -> R {
        source.read_words(|body, storage| visit(&SlabRead::split(body, storage)))
    }
}

impl<'a> SlabRead<'a> {
    #[inline]
    pub(in crate::array) fn is_shared(&self) -> bool {
        self.shared
    }

    pub(crate) fn len(&self) -> usize {
        self.data.len()
    }

    pub(in crate::array) const EMPTY: Self = Self {
        kind: DenseElementKind::Empty,
        data: &[],
        bitmap: &[],
        holes: 0,
        shared: false,
    };

    /// Share the same initialized-word proof used for numeric reads.
    /// Decode one Value at a time, never alias the storage as a Value slice.
    #[inline]
    pub(super) fn tagged_words(&self) -> Option<&'a [u64]> {
        if self.kind != DenseElementKind::Tagged {
            return None;
        }
        self.live_words(0, self.len())
    }

    #[inline]
    pub(crate) fn iter(&self) -> impl ExactSizeIterator<Item = Value> + '_ {
        let contiguous = self
            .bitmap
            .is_empty()
            .then(|| self.live_words(0, self.len()).expect("live prefix"));
        (0..self.len()).map(move |index| match contiguous {
            Some(words) => self.kind.decode_present(words[index]),
            None => self.get(index).expect("live dense slot"),
        })
    }

    pub(in crate::array) fn copy_packed_code_units(
        &self,
        first: usize,
        output: &mut [u16],
    ) -> bool {
        let Some(end) = first.checked_add(output.len()) else {
            return false;
        };
        if self.kind() != DenseElementKind::PackedInt32 {
            return false;
        }
        let Some(words) = self.live_words(first, end) else {
            return false;
        };
        for (unit, &word) in output.iter_mut().zip(words) {
            *unit = word as u16;
        }
        true
    }

    /// The storage and header come from the same in-cell borrow. A
    /// converted tagged slab can retain an obsolete numeric bitmap.
    /// Neither that bitmap nor the allocator's padding is readable.
    #[inline(always)]
    pub(super) fn split(body: &ElementSlabBody, storage: &'a [u64]) -> Self {
        assert!(
            std::ptr::eq(body.tail.as_ptr(), storage.as_ptr()),
            "mismatched dense storage"
        );
        let kind = body.kind();
        let (data, rest) = storage.split_at(body.capacity());
        let count = if kind.is_holey_numeric() {
            ElementSlabBody::bitmap_words_for(body.len())
        } else {
            0
        };
        Self {
            kind,
            data: &data[..body.len()],
            bitmap: &rest[..count],
            holes: body.hole_count,
            shared: body.is_shared(),
        }
    }

    pub(in crate::array) fn kind(&self) -> DenseElementKind {
        self.kind
    }

    pub(in crate::array) fn data(&self) -> &[u64] {
        self.data
    }

    pub(in crate::array) fn hole_count(&self) -> u32 {
        self.holes
    }

    pub(in crate::array) fn bitmap_words(&self) -> &[u64] {
        self.bitmap
    }

    #[inline]
    fn has_numeric_hole(&self, start: usize, end: usize) -> bool {
        if self.bitmap.is_empty() {
            return false;
        }
        // A complete numeric prefix already carries its exact hole count.
        // Keep scalar reads on the single-bit path. A zero count never
        // authorizes a read on its own, even during a structural edit.
        if end - start > 1 && start == 0 && end == self.len() && self.holes != 0 {
            return true;
        }
        bitmap::any(self.bitmap, start, end)
    }

    #[inline(always)]
    fn live_words(&self, start: usize, end: usize) -> Option<&'a [u64]> {
        let words = self.data.get(start..end)?;
        if self.has_numeric_hole(start, end) {
            return None;
        }
        Some(words)
    }

    /// The image starts zeroed. Preserve numeric bits verbatim and keep
    /// tagged hole sentinels. Never inspect numeric holes, spare capacity
    /// or the retired bitmap of a slab that widened to tagged storage.
    pub(super) fn write_image_tail(&self, capacity: usize, out: &mut [u8]) {
        let (words, bitmap) = out.as_chunks_mut::<8>().0.split_at_mut(capacity);
        if self.bitmap.is_empty() {
            let live = self.live_words(0, self.len()).expect("dense prefix");
            for (dst, &word) in words[..self.len()].iter_mut().zip(live) {
                *dst = word.to_ne_bytes();
            }
            return;
        }
        for (dst, &holes) in bitmap[..self.bitmap.len()].iter_mut().zip(self.bitmap) {
            *dst = holes.to_ne_bytes();
        }
        for index in bitmap::present(self.bitmap, self.len()) {
            let i = index as usize;
            let word = self.live_words(i, i + 1).expect("present numeric word")[0];
            words[i] = word.to_ne_bytes();
        }
    }

    /// The initializer owns this unexposed tail. Keep the initialized-word
    /// proof local to the read pin, and reject any attempt to narrow a run.
    pub(super) fn copy_range_to(&self, start: usize, target: DenseElementKind, dst: &mut [u64]) {
        let end = start.checked_add(dst.len()).expect("dense range overflow");
        let words = self.live_words(start, end).expect("admitted dense range");
        if target.packed() == self.kind.packed() {
            dst.copy_from_slice(words);
        } else if target.is_double() && self.kind.is_int32() {
            // Widen directly without boxing each integer as a Value.
            for (slot, &word) in dst.iter_mut().zip(words) {
                *slot = f64::from(word as i32).to_bits();
            }
        } else {
            assert_eq!(target, DenseElementKind::Tagged);
            for (slot, &word) in dst.iter_mut().zip(words) {
                *slot = self.kind.decode_present(word).to_bits();
            }
        }
    }

    #[inline]
    pub(crate) fn get(&self, index: usize) -> Option<Value> {
        let word = self.data.get(index)?;
        if self.has_numeric_hole(index, index + 1) {
            return Some(Value::hole());
        }
        Some(self.kind.decode_present(*word))
    }

    /// Check all numeric holes once before iterating. Tagged holes have a
    /// defined bit pattern, so a tagged caller must still admit them itself.
    pub(in crate::array) fn decoded_words(
        &self,
        range: std::ops::Range<usize>,
    ) -> Option<impl ExactSizeIterator<Item = Value> + '_> {
        let words = self.live_words(range.start, range.end)?;
        Some(words.iter().map(|&word| self.kind.decode_present(word)))
    }

    /// Admit the complete range before the caller mutates any output.
    #[inline]
    pub(in crate::array) fn present_values(
        &self,
        range: std::ops::Range<usize>,
    ) -> Option<impl ExactSizeIterator<Item = Value> + '_> {
        let words = self.live_words(range.start, range.end)?;
        if self.kind == DenseElementKind::Tagged && words.contains(&Value::hole().to_bits()) {
            return None;
        }
        Some(words.iter().map(|&word| self.kind.decode_present(word)))
    }

    /// Whether the live slots `[start, end)` hold a hole.
    #[must_use]
    pub(in crate::array) fn has_hole_in(&self, start: usize, end: usize) -> bool {
        self.kind == DenseElementKind::Empty || self.present_values(start..end).is_none()
    }

    /// Return the highest present index, skipping whole numeric hole blocks.
    pub(in crate::array) fn last_present(&self, start: usize, end: usize) -> Option<usize> {
        if start >= end || end > self.len() {
            return None;
        }
        if let Some(values) = self.tagged_words() {
            return values[start..end]
                .iter()
                .rposition(|&bits| bits != Value::hole().to_bits())
                .map(|offset| start + offset);
        }
        if self.bitmap.is_empty() {
            return Some(end - 1);
        }
        bitmap::last_present(self.bitmap, start, end)
    }

    /// Numeric slabs maintain the exact count. Tagged slabs use a sentinel
    /// and let the consumer discover holes during its single pass.
    pub(in crate::array) fn present_count(&self) -> Option<usize> {
        (self.kind != DenseElementKind::Tagged).then(|| self.len() - self.holes as usize)
    }

    pub(in crate::array) fn present_indices(&self) -> impl Iterator<Item = u32> + '_ {
        let tagged = self.tagged_words();
        let contiguous = if self.bitmap.is_empty() {
            self.len()
        } else {
            0
        };
        (0..contiguous as u32)
            .filter(move |&i| {
                tagged.is_none_or(|words| words[i as usize] != Value::hole().to_bits())
            })
            .chain(bitmap::present(self.bitmap, self.len()))
    }

    #[cfg(test)]
    pub(crate) fn to_vec(&self) -> Vec<Value> {
        self.iter().collect()
    }

    pub(in crate::array) fn save_removed(
        &self,
        start: usize,
        delete: usize,
        removed: Option<&mut smallvec::SmallVec<[Value; 8]>>,
    ) {
        if let Some(removed) = removed {
            let range = start..start + delete;
            removed.extend(
                self.decoded_words(range)
                    .expect("admitted live splice range"),
            );
        }
    }
}

impl SlabMut<'_> {
    /// Temporarily read the same reservation without resolving a second pin.
    #[inline]
    pub(in crate::array) fn read(&self) -> SlabRead<'_> {
        SlabRead::split(self.header, self.storage)
    }
}
