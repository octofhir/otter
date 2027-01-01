//! Construct or extend a dense slab within the allocator's typed reservation.
//!
//! # Contents
//! - [Writer] separates the element capacity from the numeric hole bitmap.
//! - [SlabInit] reads rooted sources after admission or registers inside a fixed group.
//! - [SlabRead] keeps the reloaded source and its words pinned together.
//! - [Writer::copy_prefix] carries numeric holes through growth and concatenation.
//! - [Writer::splice] transfers retained ranges directly into their final positions.
//! - [Writer::publish] finishes the reserve and commits the dirty range.
//! - [ElementSlabBody::extend_capacity] relocates a private slab's bitmap before growth becomes visible.
//!
//! # Invariants
//! Collecting and grouped placements receive their tail directly from the allocator.
//! The reservation starts zeroed, including holes and spare words. The
//! entire live bitmap is installed before publishing a numeric prefix.
//!
//! # See also
//! [super::ElementSlabBody] owns subsequent in-place mutations and tracing.

#![forbid(unsafe_code)]

use super::{DenseElementKind, DenseInput, ElementSlabBody, SlabInit, SlabRead, Value, bitmap};

struct Writer<'a> {
    kind: DenseElementKind,
    data: &'a mut [u64],
    bitmap: &'a mut [u64],
}

#[derive(Default)]
struct Filled {
    len: usize,
    holes: u32,
}

impl<'a> Writer<'a> {
    #[inline]
    fn new(capacity: usize, kind: DenseElementKind, tail: &'a mut [u64]) -> Self {
        let (data, bitmap) = tail.split_at_mut(capacity);
        debug_assert_eq!(
            bitmap.len(),
            if kind.reserves_bitmap() {
                ElementSlabBody::bitmap_words_for(capacity)
            } else {
                0
            }
        );
        Self { kind, data, bitmap }
    }

    /// Consume the reservation before exposing any slots. A concatenation
    /// finishes the reserve once, after both input pins have been released.
    #[inline]
    fn publish(self, header: &mut ElementSlabBody, filled: Filled, shared: bool) {
        let Filled { len, holes } = filled;
        assert!(holes == 0 || self.kind.is_holey_numeric());
        header.hole_count = holes;
        if !shared && self.kind == DenseElementKind::Tagged {
            header.mark_dirty_range(0, len);
        }
        header.set_len(len);
        header.shared = u8::from(shared);
    }

    /// Copy opaque holes along with their bitmap. The last bitmap block
    /// is already clear past the prefix, including any future suffix bits.
    fn copy_prefix(&mut self, source: &SlabRead<'_>) -> Filled {
        if source.kind().packed() != self.kind.packed() {
            if !source.kind().is_holey_numeric() {
                return self.append_range(Filled::default(), source, 0, source.len());
            }
            return self.encode(source.len(), source.iter());
        }
        self.data[..source.len()].copy_from_slice(source.data());
        let bitmap = source.bitmap_words();
        self.bitmap[..bitmap.len()].copy_from_slice(bitmap);
        Filled {
            len: source.len(),
            holes: source.hole_count(),
        }
    }

    /// Slice and append admit a range with no numeric holes. The new
    /// suffix needs no bitmap bits, even after a holey prefix.
    fn append_range(
        &mut self,
        prefix: Filled,
        source: &SlabRead<'_>,
        start: usize,
        count: usize,
    ) -> Filled {
        let end = prefix
            .len
            .checked_add(count)
            .expect("dense append overflow");
        source.copy_range_to(start, self.kind, &mut self.data[prefix.len..end]);
        Filled { len: end, ..prefix }
    }

    fn splice(
        &mut self,
        source: Option<&SlabRead<'_>>,
        start: usize,
        delete: usize,
        items: &[Value],
    ) -> Filled {
        let len = source.map_or(0, SlabRead::len);
        assert!(start <= len && delete <= len - start);
        let new_len = (len - delete)
            .checked_add(items.len())
            .expect("splice length");
        assert!(new_len <= self.data.len());
        let Some(source) = source else {
            return self.encode(new_len, items.iter().copied());
        };
        let after = start + delete;
        let tail = start + items.len();
        if !source.kind().is_holey_numeric() && !self.kind.is_holey_numeric() {
            source.copy_range_to(0, self.kind, &mut self.data[..start]);
            source.copy_range_to(after, self.kind, &mut self.data[tail..new_len]);
            self.write_present(start, items.len(), items.iter().copied());
            return Filled {
                len: new_len,
                ..Filled::default()
            };
        }
        if self.kind.is_holey_numeric() && source.kind().packed() == self.kind.packed() {
            // The retained payload can contain numeric holes. Copy
            // opaque words and reconstruct their exact bits before publish.
            let src = source.data();
            self.data[..start].copy_from_slice(&src[..start]);
            self.data[tail..new_len].copy_from_slice(&src[after..]);
            let inserted = &mut self.data[start..tail];
            let kind = self.kind;
            let blocks = bitmap::splice(
                source.bitmap_words(),
                start..after,
                items.len(),
                new_len,
                |index| {
                    let value = items[index];
                    let hole = value.is_hole();
                    inserted[index] = if hole { 0 } else { kind.present_word(value) };
                    hole
                },
            );
            let mut holes = 0;
            for (index, word) in blocks.enumerate() {
                self.bitmap[index] = word;
                holes += word.count_ones();
            }
            return Filled {
                len: new_len,
                holes,
            };
        }
        let read = |i| source.get(i).expect("live splice input");
        self.encode(
            new_len,
            (0..start)
                .map(read)
                .chain(items.iter().copied())
                .chain((after..len).map(read)),
        )
    }

    /// In the packed and tagged cases select the encoding once per run.
    #[inline]
    fn write_present(&mut self, start: usize, len: usize, mut input: impl Iterator<Item = Value>) {
        let dst = &mut self.data[start..][..len];
        match self.kind {
            DenseElementKind::Tagged => {
                for slot in dst {
                    *slot = input.next().expect("tagged element").to_bits();
                }
            }
            DenseElementKind::PackedInt32 => {
                for slot in dst {
                    let integer = input
                        .next()
                        .and_then(Value::as_i32)
                        .expect("integer element");
                    *slot = u64::from(integer as u32);
                }
            }
            DenseElementKind::PackedDouble => {
                for slot in dst {
                    *slot = input
                        .next()
                        .and_then(Value::as_f64)
                        .expect("number element")
                        .to_bits();
                }
            }
            _ => unreachable!("present elements require packed or tagged storage"),
        }
    }

    /// Accumulate each bitmap word in a register. No per-element read of a
    /// partially initialized bitmap and no zero-fill of the live bitmap.
    fn encode(&mut self, len: usize, mut input: impl Iterator<Item = Value>) -> Filled {
        if !self.kind.is_holey_numeric() {
            self.write_present(0, len, input);
            return Filled {
                len,
                ..Filled::default()
            };
        }
        let integer = self.kind.is_int32();
        let mut holes = 0;
        for (block, words) in self.data[..len].chunks_mut(64).enumerate() {
            let mut bits = 0_u64;
            for (bit, slot) in words.iter_mut().enumerate() {
                let value = input.next().expect("live element");
                let word = if value.is_hole() {
                    bits |= 1_u64 << bit;
                    0
                } else if integer {
                    u64::from(value.as_i32().expect("integer element") as u32)
                } else {
                    value.as_f64().expect("number element").to_bits()
                };
                *slot = word;
            }
            self.bitmap[block] = bits;
            holes += bits.count_ones();
        }
        Filled { len, holes }
    }

    fn repeated(&mut self, value: Value) -> Filled {
        let word = self.kind.present_word(value);
        let len = self.data.len();
        self.data.fill(word);
        Filled {
            len,
            ..Filled::default()
        }
    }
}

impl ElementSlabBody {
    /// The allocator lends the entire extended word reservation, excluding
    /// alignment padding. Move the live bitmap before its old position is
    /// reused for data. A short extension can overlap the old bitmap.
    pub(super) fn extend_capacity(
        &mut self,
        storage: &mut [u64],
        (capacity, kind): (usize, DenseElementKind),
    ) {
        let previous = self.capacity();
        debug_assert!(capacity > previous && !self.is_shared());
        debug_assert_eq!(kind, self.kind());
        debug_assert_eq!(storage.len(), Self::trailing_words(capacity, kind));
        let published = u32::try_from(capacity).expect("extended capacity exceeds u32");
        if self.hole_count != 0 {
            let blocks = Self::bitmap_words_for(self.len());
            storage.copy_within(previous..previous + blocks, capacity);
        }
        // The allocator already cleared the extension. Clear only the
        // displaced bitmap prefix that now belongs to the data bank.
        let old_end = Self::trailing_words(previous, kind);
        storage[previous..capacity.min(old_end)].fill(0);
        self.capacity = published;
    }

    pub(super) fn copy_private(&mut self, tail: &mut [u64], source: otter_gc::GcRef<'_, Self>) {
        let mut writer = Writer::new(self.capacity(), self.kind(), tail);
        let filled = SlabRead::with_pin(source, |view| writer.copy_prefix(view));
        writer.publish(self, filled, false);
    }

    #[inline]
    pub(super) fn initialize(
        &mut self,
        read: otter_gc::InitRead<'_>,
        tail: &mut [u64],
        plan: SlabInit<'_, '_>,
    ) {
        let mut writer = Writer::new(self.capacity(), self.kind(), tail);
        let shared = matches!(plan, SlabInit::Shared(_));
        let filled = match plan {
            SlabInit::Prefix(Some(source)) => {
                SlabRead::with_local(&read, &source, |view| writer.copy_prefix(view))
            }
            SlabInit::Prefix(None) => Filled::default(),
            SlabInit::Concat { prefix, suffix } => {
                // The roots may alias during self-append. Release the first
                // pin before borrowing the second, even in that case.
                let copied = SlabRead::with_local(&read, &prefix, |view| writer.copy_prefix(view));
                SlabRead::with_local(&read, &suffix, |view| {
                    writer.append_range(copied, view, 0, view.len())
                })
            }
            SlabInit::Range {
                source,
                start,
                count,
            } => SlabRead::with_local(&read, &source, |view| {
                writer.append_range(Filled::default(), view, start, count)
            }),
            SlabInit::Splice {
                source,
                start,
                delete,
                items,
                removed,
            } => {
                let items = items.borrow();
                if let Some(source) = source {
                    SlabRead::with_local(&read, &source, |view| {
                        view.save_removed(start, delete, removed);
                        writer.splice(Some(view), start, delete, &items)
                    })
                } else {
                    writer.splice(None, start, delete, &items)
                }
            }
            SlabInit::Repeated(value) => writer.repeated(value.get()),
            SlabInit::Values(DenseInput::Registers(values)) => {
                assert_eq!(values.len(), self.capacity());
                writer.encode(values.len(), values.iter())
            }
            SlabInit::Values(DenseInput::Pending(values) | DenseInput::Published(values)) => {
                assert_eq!(values.len(), self.capacity());
                writer.encode(values.len(), values.iter().map(std::cell::Cell::get))
            }
            SlabInit::Shared(values) => {
                assert_eq!(values.len(), self.capacity());
                writer.encode(values.len(), values.iter().copied())
            }
        };
        writer.publish(self, filled, shared);
    }
}
