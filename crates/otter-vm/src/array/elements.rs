//! GC-owned dense storage for ordinary JavaScript arrays.
//!
//! Numeric arrays keep IEEE-754 payloads unboxed. A side bitmap distinguishes
//! holes from every possible double bit pattern, including NaN and negative
//! zero. Storage widens monotonically to tagged `Value` words when a
//! non-number is written; it never narrows again.
//!
//! # Contents
//! - [bitmap] copies overlapping hole ranges in whole words.
//! - [initialize] writes typed words and relocates bitmap blocks on in-place growth.
//! - [read] decodes a source prefix and writes initialized words into images.
//! - [write] edits private slabs through the allocator's exclusive word borrow.
//! - [SlabInit] separates rooted input from noncollecting register and group placement.
//! - [`DenseElementKind`] — the JIT-visible storage classification.
//! - [`ElementSlabBody`] — fixed header followed by element words and,
//!   for numeric slabs, a hole bitmap.
//! - Root-aware allocation, including full initialization before publication,
//!   and heap-borrowed access to shared copy sources.
//! - [`alloc_shared_slab`] and [`copy_private_no_collect`] — copy-on-write
//!   boilerplate storage and its non-collecting copy-out.
//! - Scalar and contiguous writes preserve representation and dirty intervals.
//!
//! # Invariants
//! - All capacity and bitmap words are initialized. The live prefix and
//!   hole bits determine which words represent values.
//! - Every element word is eight bytes for every kind, so numeric-to-tagged
//!   widening takes place in the same slab without allocation.
//! - Packed numeric variants have no holes in the live prefix. Both holey
//!   variants use the bitmap, so no element payload serves as a sentinel.
//! - Only `Tagged` slabs trace their live prefix. The kind is published only
//!   after every converted `Value` word has been initialized.
//! - Full tracing visits the complete tagged prefix. Minor remembered-parent
//!   tracing visits a conservative dirty interval and retains any slots whose
//!   targets remain young after relocation. The tracer identifies passes
//!   that need this bookkeeping. Every write that can introduce or
//!   move a GC edge updates the interval; generated primitive stores need not.
//! - A private slab at the end of the active young buffer can grow in place.
//!   Copying growth and relocation update the owning array's slab handle.
//! - A shared slab is a literal site's boilerplate in old space,
//!   holding only old cells and immediates, and may back many arrays. Every
//!   mutator asserts it is private; an array copies a shared slab out before
//!   its first write. Only two sampling bytes change on a shared slab,
//!   never its representation, data words or bitmap.
//!
//! # See also
//! - [`crate::array::ArrayBody`]
//! - [`crate::value_slab`] — tagged-only storage used by native captures.

#![forbid(unsafe_code)]

use crate::Value;
#[cfg(test)]
use crate::heap_read::CurrentMutation as _;
use crate::heap_read::CurrentPayload as _;
use otter_gc::BodyTracer;
use otter_gc::heap::PendingRoots;
use std::sync::atomic::{AtomicU8, Ordering};

mod bitmap;
mod initialize;
mod read;
#[cfg(test)]
mod remembered_tests;
mod write;

pub(crate) use read::SlabRead;

/// Borrow a non-null slab under the current heap phase. The live prefix
/// and bitmap are both derived from the allocation's word capacity.
#[inline(always)]
pub(super) fn read_slab<R>(
    heap: &otter_gc::GcHeap,
    slab: ElementSlabHandle,
    visit: impl FnOnce(&SlabRead<'_>) -> R,
) -> R {
    crate::heap_read::inspect(heap, slab, |pin| SlabRead::with_pin(pin, visit))
}

/// Follow string links directly from the current slab. An absent
/// element or a coercing value stops the fast join before allocation.
#[inline(always)]
pub(crate) fn string_links<'h>(
    slab: otter_gc::GcRef<'h, ElementSlabBody>,
    count: usize,
    visit: impl FnMut(usize, Option<otter_gc::GcRef<'h, crate::string::JsStringBody>>),
) -> Option<()> {
    crate::heap_read::word_links(
        slab,
        count,
        |body, words| SlabRead::split(body, words).tagged_words(),
        |bits| {
            let value = Value::from_abi_bits(bits);
            if value.is_nullish() {
                Some(crate::string::JsStringHandle::null())
            } else {
                value.as_string_gc()
            }
        },
        visit,
    )
}

/// The census already has a live-page grant, so no second lookup is needed.
pub(crate) fn visit_function_ids(
    live: otter_gc::LivePayload<'_>,
    visitor: &mut dyn FnMut(u32),
) -> bool {
    let Some((body, words)) = live.downcast_words::<ElementSlabBody>() else {
        return false;
    };
    if let Some(values) = SlabRead::split(body, words).tagged_words() {
        for &bits in values {
            crate::code_liveness::visit_value(&Value::from_abi_bits(bits), visitor);
        }
    }
    true
}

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
    /// Decode an initialized slot after its numeric hole bit has been ruled out.
    /// Reads and in-place widening must produce the same canonical boxed word.
    #[inline]
    fn decode_present(self, word: u64) -> Value {
        match self {
            Self::PackedInt32 | Self::HoleyInt32 => Value::number_i32(word as i32),
            Self::PackedDouble | Self::HoleyDouble => Value::number_f64(f64::from_bits(word)),
            Self::Tagged => Value::from_abi_bits(word),
            Self::Empty => unreachable!("materialized slab kind"),
        }
    }

    /// Encode one repeated value after the target representation is known.
    /// A numeric hole only updates the bitmap and never comes through here.
    fn present_word(self, value: Value) -> u64 {
        match self {
            Self::PackedInt32 | Self::HoleyInt32 => u64::from(value.as_i32().unwrap() as u32),
            Self::PackedDouble | Self::HoleyDouble => value.as_f64().unwrap().to_bits(),
            Self::Tagged => value.to_bits(),
            Self::Empty => unreachable!("materialized slab kind"),
        }
    }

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
    kind: AtomicU8,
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
    /// Address marker for the aligned in-cell tail. Its extent comes from
    /// the allocating layout, never from a stack-resident pending header.
    tail: [u64; 0],
}

/// A private slab and its trailing reservation from one exclusive GC pin.
/// The initialized reservation includes spare slots and any bitmap words.
pub(super) struct SlabMut<'a> {
    header: &'a mut ElementSlabBody,
    storage: &'a mut [u64],
}

const _: () = {
    assert!(size_of::<ElementSlabBody>() == 24);
    assert!(std::mem::offset_of!(ElementSlabBody, tail) == size_of::<ElementSlabBody>());
};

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
            kind: AtomicU8::new(kind as u8),
            shared: 0,
            sampled_shells: AtomicU8::new(0),
            sampled_copies: AtomicU8::new(0),
            dirty_start: u32::MAX,
            dirty_end: 0,
            tail: [],
        }
    }

    #[inline]
    fn trailing_words(capacity: usize, kind: DenseElementKind) -> usize {
        if kind.reserves_bitmap() {
            capacity
                .checked_add(Self::bitmap_words_for(capacity))
                .expect("array hole bitmap size overflow")
        } else {
            capacity
        }
    }

    #[must_use]
    pub(crate) fn trailing_bytes(capacity: usize, kind: DenseElementKind) -> usize {
        Self::trailing_words(capacity, kind)
            .checked_mul(size_of::<u64>())
            .expect("array element storage size overflow")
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
    pub(crate) fn kind(&self) -> DenseElementKind {
        DenseElementKind::from_raw(self.kind.load(Ordering::Relaxed))
            .expect("invalid dense slab kind")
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
    const fn bitmap_words_for(capacity: usize) -> usize {
        capacity.div_ceil(64)
    }

    /// The relocated header precedes the second word. Shift the dirty
    /// interval into the new coordinates and discard an empty interval.
    pub(super) fn drop_trimmed_head(&mut self) {
        debug_assert_eq!(self.kind(), DenseElementKind::Tagged);
        self.capacity -= 1;
        self.len -= 1;
        if self.dirty_start < self.dirty_end {
            self.dirty_start = self.dirty_start.saturating_sub(1);
            self.dirty_end = self.dirty_end.saturating_sub(1);
            if self.dirty_start >= self.dirty_end {
                self.dirty_start = u32::MAX;
                self.dirty_end = 0;
            }
        }
    }

    /// The native store has written a tagged word. On append the
    /// native caller publishes the new length immediately after the barrier.
    /// The heap records its incoming edge under the same write pin.
    #[inline]
    pub(crate) fn mark_generated_slot(&mut self, index: usize) {
        self.assert_private();
        assert!(
            self.kind() == DenseElementKind::Tagged
                && index <= self.len()
                && index < self.capacity()
        );
        self.mark_dirty_range(index, index + 1);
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

    /// Publish a fully initialized live prefix.
    fn set_len(&mut self, len: usize) {
        self.assert_private();
        assert!(len <= self.capacity());
        self.len = len as u32;
        self.repack_if_full(self.kind());
    }

    #[inline]
    fn repack_if_full(&mut self, kind: DenseElementKind) -> DenseElementKind {
        debug_assert_eq!(self.kind(), kind);
        if self.hole_count == 0 && kind.is_holey_numeric() {
            let packed = kind.packed();
            self.kind.store(packed as u8, Ordering::Relaxed);
            return packed;
        }
        kind
    }
}

/// Extend a private slab with unchanged representation without moving it.
pub(super) fn try_extend_young_slab(
    heap: &mut otter_gc::GcHeap,
    slab: ElementSlabHandle,
    capacity: usize,
    kind: DenseElementKind,
) -> bool {
    !slab.is_null()
        && crate::heap_read::grow_words(
            heap,
            slab,
            (capacity, kind),
            |body, (capacity, kind)| {
                (!body.is_shared()
                    && body.kind() == kind
                    && capacity > body.capacity()
                    && capacity <= super::MAX_DENSE_INDEX)
                    .then(|| ElementSlabBody::trailing_words(capacity, kind))
            },
            ElementSlabBody::extend_capacity,
        )
}

impl otter_gc::SafeTraceable for ElementSlabBody {
    const PARALLEL_TRACE: Option<otter_gc::trace::ParallelTrace<Self>> =
        Some(otter_gc::trace::ParallelTrace::ENABLED);
    otter_gc::image_scalars!(
        capacity,
        len,
        hole_count,
        kind,
        shared,
        sampled_shells,
        sampled_copies,
        dirty_start,
        dirty_end;
        skip tail;
        |body, out| {
            SlabRead::split(body, body.image_words()).write_image_tail(body.capacity(), out);
        }
    );
    const TYPE_TAG: u8 = ELEMENT_SLAB_BODY_TYPE_TAG;

    // The fixed prefix and pending stack value contain no outgoing edges.
    fn trace_slots_safe(&mut self, _: &mut BodyTracer<'_>) {}

    const WORD_TRACE: Option<otter_gc::trace::WordTrace<Self>> =
        Some(otter_gc::trace::WordTrace::new(Self::trace_words));

    const CONCURRENT_MARKING: bool = true;
    // A Rust word edit borrows the complete private tail exclusively. Old
    // slabs must exclude snapshot readers for the duration of that borrow.
    const LAYOUT_LOCKED: bool = true;

    /// Read the published kind before its payload. The conversion's
    /// release publishes a tagged slab only after its words were boxed.
    fn trace_concurrent_snapshot(
        snapshot: otter_gc::trace::ConcurrentSnapshot<'_, Self>,
        visit: &mut otter_gc::raw::ConcurrentSlotVisitor<'_>,
    ) -> bool {
        snapshot.tagged_words(
            otter_gc::gc_field!(ElementSlabBody, kind),
            DenseElementKind::Tagged as u8,
            otter_gc::gc_field!(ElementSlabBody, len),
            otter_gc::gc_field!(ElementSlabBody, capacity),
            |bits| Value::trace_concurrent_bits(bits, visit),
        )
    }
}

impl ElementSlabBody {
    /// Promoted slabs must retain slots whose children remain young. A
    /// remembered walk consumes the previous range before rebuilding it.
    fn trace_words(
        &mut self,
        words: &mut [u64],
        visitor: &mut BodyTracer<'_>,
        pass: otter_gc::trace::WordPass,
    ) {
        use otter_gc::trace::WordPass;
        let (start, end) = match pass {
            WordPass::Full => (0, self.len()),
            WordPass::Remembered => {
                let start = std::mem::replace(&mut self.dirty_start, u32::MAX).min(self.len);
                let end = std::mem::replace(&mut self.dirty_end, 0).min(self.len);
                (start as usize, end as usize)
            }
        };
        if self.kind() != DenseElementKind::Tagged || start >= end {
            return;
        }
        let mut first = end;
        let mut last = 0;
        let live = &mut words[start..end];
        for (index, word) in (start..end).zip(live) {
            if Value::trace_array_element(word, visitor) {
                first = first.min(index);
                last = index + 1;
            }
        }
        if last != 0 {
            self.mark_dirty_range(first, last);
        }
    }
}

/// Allocate an empty slab. The caller initializes words and then
/// publishes its live length without another allocation.
#[cfg(test)]
pub(crate) fn alloc_element_slab(
    heap: &mut otter_gc::GcHeap,
    capacity: usize,
    kind: DenseElementKind,
    placement: otter_gc::SitePlacement,
    external_visit: &mut PendingRoots<'_>,
) -> Result<ElementSlabHandle, otter_gc::OutOfMemory> {
    debug_assert!(capacity != 0);
    alloc_initialized_slab(
        heap,
        capacity,
        kind,
        placement,
        external_visit,
        SlabInit::Prefix(None),
    )
}

/// Register operands end before collection. The allocator traces pending
/// cells itself. Published actuals already have a frame tracing their slots.
#[derive(Clone, Copy)]
pub(crate) enum DenseInput<'a> {
    Registers(crate::literal_allocation::LiteralRegisters<'a>),
    Pending(&'a [std::cell::Cell<Value>]),
    Published(&'a [std::cell::Cell<Value>]),
}

impl<'a> DenseInput<'a> {
    pub(crate) fn pending(values: &'a mut [Value]) -> Self {
        Self::Pending(std::cell::Cell::from_mut(values).as_slice_of_cells())
    }

    pub(crate) fn len(self) -> usize {
        match self {
            Self::Pending(cells) | Self::Published(cells) => cells.len(),
            Self::Registers(registers) => registers.len(),
        }
    }
}

/// The allocator supplies an initialized bank for random writes. Each
/// collecting source is a strong root reloaded after admission. Grouped
/// slices and registers are only consumed under an admitted nursery loan.
pub(super) enum SlabInit<'a, 'items> {
    Prefix(Option<otter_gc::Local<'a, ElementSlabBody>>),
    Concat {
        prefix: otter_gc::Local<'a, ElementSlabBody>,
        suffix: otter_gc::Local<'a, ElementSlabBody>,
    },
    Range {
        source: otter_gc::Local<'a, ElementSlabBody>,
        start: usize,
        count: usize,
    },
    Splice {
        source: Option<otter_gc::Local<'a, ElementSlabBody>>,
        start: usize,
        delete: usize,
        items: &'a std::cell::RefCell<&'items mut [Value]>,
        removed: Option<&'a mut smallvec::SmallVec<[Value; 8]>>,
    },
    Repeated(&'a std::cell::Cell<Value>),
    Values(DenseInput<'a>),
    Shared(&'a [Value]),
}

impl otter_gc::heap::WordPayload for ElementSlabBody {
    type Word = u64;
}

/// The slab owns its capacity, live prefix and bitmap geometry.
#[doc(hidden)]
pub struct ElementInput<'a, 'items>(pub(super) SlabInit<'a, 'items>);

impl otter_gc::heap::DensePayload for ElementSlabBody {}

impl otter_gc::heap::SlabPayload for ElementSlabBody {
    type Slot = u64;
    type Input<'a, 'items: 'a> = ElementInput<'a, 'items>;
    #[inline]
    fn word_count(&self) -> usize {
        Self::trailing_words(self.capacity(), self.kind())
    }

    #[inline]
    fn initialize_slab<'a, 'items: 'a>(
        &mut self,
        input: ElementInput<'a, 'items>,
        read: otter_gc::InitRead<'_>,
        storage: &mut otter_gc::heap::SlabWriter<'_, u64>,
    ) {
        self.initialize(read, storage.initialized(), input.0);
    }
}

/// Fill the live prefix, bitmap and image-visible reserve before the
/// collector records the final edges. No caller gets an uninitialized body.
pub(super) fn alloc_initialized_slab(
    heap: &mut otter_gc::GcHeap,
    capacity: usize,
    kind: DenseElementKind,
    placement: otter_gc::SitePlacement,
    external_visit: &mut PendingRoots<'_>,
    plan: SlabInit<'_, '_>,
) -> Result<ElementSlabHandle, otter_gc::OutOfMemory> {
    assert!(capacity != 0);
    heap.alloc_inline_storage_at_site(
        ElementSlabBody::new(capacity, kind),
        placement,
        external_visit,
        ElementInput(plan),
    )
}

/// Allocate a literal site's shared boilerplate slab holding `values`, in
/// old space. Every cell among `values` must already be old, so the slab
/// never holds a young edge and is never written again.
pub(crate) fn alloc_shared_slab(
    heap: &mut otter_gc::GcHeap,
    values: &[Value],
    kind: DenseElementKind,
    external_visit: &mut PendingRoots<'_>,
) -> Result<ElementSlabHandle, otter_gc::OutOfMemory> {
    debug_assert!(values.iter().all(|value| {
        value
            .cell_handle()
            .is_none_or(|child| !heap.is_young(child))
    }));
    alloc_initialized_slab(
        heap,
        values.len(),
        kind,
        otter_gc::SitePlacement::Old,
        external_visit,
        SlabInit::Shared(values),
    )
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
                self.kind(),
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
    let (len, kind) = heap.read_payload(source, |slab| (slab.len(), slab.kind()));
    debug_assert!(len != 0);
    crate::heap_read::copy_cell(
        heap,
        source,
        ElementSlabBody::new(len, kind),
        ElementSlabBody::trailing_words(len, kind),
        required,
        ElementSlabBody::copy_private,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Interpreter;

    #[test]
    fn dense_reserve_is_initialized_before_publication() {
        use DenseElementKind::{PackedInt32, Tagged};
        let mut heap = otter_gc::GcHeap::new().unwrap();
        for kind in [PackedInt32, Tagged] {
            for capacity in [65, otter_gc::page::LARGE_OBJECT_THRESHOLD / 8 + 1] {
                let slab = alloc_element_slab(
                    &mut heap,
                    capacity,
                    kind,
                    otter_gc::SitePlacement::Old,
                    &mut |_| {},
                )
                .unwrap();
                crate::heap_read::inspect(&heap, slab, |pin| {
                    pin.read_words(|body, words| {
                        assert_eq!(body.len(), 0);
                        assert_eq!(words.len(), ElementSlabBody::trailing_words(capacity, kind));
                        assert!(words.iter().all(|word| *word == 0));
                    });
                });
            }
        }
    }

    #[test]
    fn single_slot_growth_moves_an_overlapping_multiword_bitmap() {
        let kind = DenseElementKind::HoleyInt32;
        let mut body = ElementSlabBody::new(129, kind);
        body.len = 129;
        body.hole_count = 3;
        let mut storage = [0u64; 133];
        storage[128..132].copy_from_slice(&[77, 2, 4, 1]);
        body.extend_capacity(&mut storage, (130, kind));
        assert_eq!(body.capacity(), 130);
        assert_eq!(&storage[128..], &[77, 0, 2, 4, 1]);
    }

    #[test]
    fn image_preserves_dense_words_without_numeric_holes_or_retired_bitmap() {
        use DenseElementKind::{PackedDouble, Tagged};
        use otter_gc::SafeTraceable;

        const CAP: usize = 72;
        const HEADER_WORDS: usize = size_of::<ElementSlabBody>() / size_of::<u64>();
        const NAN_BITS: u64 = 0x7ff8_0000_0000_0042;
        let mut heap = otter_gc::GcHeap::new().unwrap();
        let slab = alloc_element_slab(
            &mut heap,
            CAP,
            PackedDouble,
            otter_gc::SitePlacement::Old,
            &mut |_| {},
        )
        .unwrap();
        heap.install_words(slab, (), (), |header, storage, (), ()| {
            storage[..CAP].fill(u64::MAX);
            let mut body = SlabMut::new(header, storage);
            body.append_holes(66);
            body.set(0, Value::number_f64(-0.0));
            body.set(65, Value::number_f64(1.5));
            body.storage[65] = NAN_BITS;
        });
        let image = |heap: &otter_gc::GcHeap| {
            heap.read_resident(slab, |body| {
                let mut bytes = [[0; 8]; HEADER_WORDS + CAP + 2];
                ElementSlabBody::IMAGE_WRITER.unwrap()(body, bytes.as_flattened_mut());
                bytes.map(u64::from_ne_bytes)
            })
        };
        let numeric = image(&heap);
        let tail = &numeric[HEADER_WORDS..];
        assert_eq!(tail[0], (-0.0_f64).to_bits());
        assert_eq!(tail[65], NAN_BITS);
        assert_eq!(&tail[1..65], &[0; 64]);
        assert_eq!(&tail[66..CAP], &[0; 6]);
        assert_eq!(&tail[CAP..], &[!1, 1]);

        heap.install_words(slab, (), (), |header, storage, (), ()| {
            SlabMut::new(header, storage).widen_for(Tagged);
        });
        let tagged = image(&heap);
        assert_eq!(tagged[HEADER_WORDS + 64], Value::hole().to_bits());
        assert_eq!(&tagged[HEADER_WORDS + CAP..], &[0, 0]);
    }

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
    fn growth_moves_overlapping_bitmap_blocks_before_publishing_capacity() {
        use DenseElementKind::{HoleyInt32, PackedInt32, Tagged};

        const HOLES: [usize; 5] = [3, 66, 131, 199, 319];
        let mut heap = otter_gc::GcHeap::new().unwrap();
        heap.set_gc_stress(0, false);
        let mut values: [Value; 320] = std::array::from_fn(|i| {
            if HOLES.contains(&i) {
                Value::hole()
            } else {
                Value::number_i32(i as i32)
            }
        });
        let slab = alloc_initialized_slab(
            &mut heap,
            values.len(),
            HoleyInt32,
            otter_gc::SitePlacement::Young(0),
            &mut |_| {},
            SlabInit::Values(DenseInput::pending(&mut values)),
        )
        .unwrap();
        // Five bitmap blocks move right by only two words. A mismatched
        // representation must leave both the old layout and LAB top intact.
        assert!(!try_extend_young_slab(&mut heap, slab, 322, PackedInt32));
        assert!(try_extend_young_slab(&mut heap, slab, 322, HoleyInt32));
        assert_eq!(heap.read_payload(slab, ElementSlabBody::capacity), 322);
        read_slab(&heap, slab, |body| {
            assert_eq!(body.to_vec().as_slice(), values.as_slice());
        });
        heap.install_words(slab, (), (), |header, storage, (), ()| {
            let mut body = SlabMut::new(header, storage);
            assert_eq!(body.bitmap_mut()[5], 0);
            for i in HOLES {
                body.set(i, Value::number_i32(i as i32));
            }
        });
        assert!(try_extend_young_slab(&mut heap, slab, 449, PackedInt32));
        heap.install_words(slab, (), (), |header, storage, (), ()| {
            let mut body = SlabMut::new(header, storage);
            assert_eq!(body.bitmap_mut(), &[0; 8]);
            body.widen_for(Tagged);
        });
        // Converted storage can still contain a retired numeric bitmap.
        assert!(try_extend_young_slab(&mut heap, slab, 514, Tagged));
        assert_eq!(heap.read_payload(slab, ElementSlabBody::capacity), 514);
        read_slab(&heap, slab, |body| {
            assert_eq!(body.len(), 320);
            for (i, value) in body.iter().enumerate() {
                assert_eq!(value.as_i32(), Some(i as i32));
            }
        });
    }

    #[test]
    fn bitmap_boundaries_survive_typed_placement_widening_and_block_truncation() {
        use crate::heap_read::RootCurrent as _;

        const HOLES: [usize; 6] = [0, 63, 64, 65, 127, 129];
        let mut heap = otter_gc::GcHeap::new().unwrap();
        let mut values: [Value; 130] = std::array::from_fn(|i| {
            if HOLES.contains(&i) {
                Value::hole()
            } else {
                Value::number_i32(i as i32)
            }
        });
        let slab = alloc_initialized_slab(
            &mut heap,
            values.len(),
            DenseElementKind::HoleyInt32,
            otter_gc::SitePlacement::Young(0),
            &mut |_| {},
            SlabInit::Values(DenseInput::pending(&mut values)),
        )
        .unwrap();
        // Reload the source after a collecting admission and transfer all
        // live bitmap blocks, including the last partial block.
        let scope = otter_gc::HandleScope::new(heap.handle_stack());
        let source = scope.local(slab, &heap);
        heap.set_gc_stress(1, false);
        let cycles = heap.gc_cycle_counts();
        let slab = alloc_initialized_slab(
            &mut heap,
            values.len(),
            DenseElementKind::HoleyInt32,
            otter_gc::SitePlacement::Young(0),
            &mut |_| {},
            SlabInit::Prefix(Some(source)),
        )
        .unwrap();
        assert_ne!(heap.gc_cycle_counts(), cycles);
        heap.install_words(slab, (), (), |header, storage, (), ()| {
            let mut body = SlabMut::new(header, storage);
            assert_eq!(body.header.hole_count, HOLES.len() as u32);
            for start in [0, 1, 62, 63, 64, 65, 66, 127, 128, 129, 130] {
                for end in start..=body.len() {
                    assert_eq!(
                        body.read().has_hole_in(start, end),
                        HOLES.iter().any(|hole| (start..end).contains(hole))
                    );
                }
            }
            body.set(64, Value::number_f64(-0.0));
            assert_eq!(body.kind(), DenseElementKind::HoleyDouble);
            assert!(body.get(64).unwrap().as_f64().unwrap().is_sign_negative());
            body.truncate(65);
            assert_eq!(body.bitmap_mut(), &[1 | 1_u64 << 63, 0, 0]);
            assert_eq!(body.header.hole_count, 2);
            body.truncate(64);
            body.truncate(1);
            assert_eq!(body.header.hole_count, 1);
            body.truncate(0);
            assert_eq!(body.kind(), DenseElementKind::PackedDouble);
            assert_eq!(body.bitmap_mut(), &[0; 3]);

            // Move into the reserved tail, then overwrite both holes with
            // present values. Only the final move may repack the slab.
            body.append(0, Value::hole());
            body.append(1, Value::number_i32(7));
            body.move_within(0, 64, 2);
            assert_eq!(body.header.hole_count, 2);
            body.move_within(1, 64, 1);
            assert_eq!(body.kind(), DenseElementKind::HoleyDouble);
            body.move_within(1, 0, 1);
            assert_eq!(body.kind(), DenseElementKind::PackedDouble);
            assert_eq!(body.get(0).and_then(Value::as_f64), Some(7.0));

            // One full hole block, one fully present block and one mixed
            // tail exercise all widening paths before tagged publication.
            body.truncate(0);
            body.append_holes(64);
            for i in 64..129 {
                body.append(i, Value::number_i32(-(i as i32)));
            }
            body.append_holes(130);
            assert!(body.read().present_indices().eq(64..129));
            assert_eq!(body.read().present_count(), Some(65));
            let expected = body.read().to_vec();
            body.widen_for(DenseElementKind::Tagged);
            assert_eq!(body.read().to_vec(), expected);
            assert_eq!(body.kind(), DenseElementKind::Tagged);
            assert_eq!(body.header.hole_count, 0);
            body.truncate(129);
            body.append_holes(130);
            assert!(body.read().present_indices().eq(64..129));
            assert_eq!(body.read().to_vec(), expected);
        });

        // Tagged conversion leaves stale bitmap words after the data.
        // A pinned prefix copy must ignore them even across evacuation.
        let source = scope.local(slab, &heap);
        let copy = alloc_initialized_slab(
            &mut heap,
            257,
            DenseElementKind::Tagged,
            otter_gc::SitePlacement::Young(0),
            &mut |_| {},
            SlabInit::Prefix(Some(source)),
        )
        .unwrap();
        read_slab(&heap, copy, |body| {
            assert_eq!(body.len(), 130);
            assert!(body.has_hole_in(0, 64));
            assert!(!body.has_hole_in(64, 129));
            assert!(body.has_hole_in(129, 130));
            assert_eq!(body.get(128).and_then(Value::as_f64), Some(-128.0));
        });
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
        interp
            .gc_heap_mut()
            .install_words(slab, (), (), |header, storage, (), ()| {
                let mut body = SlabMut::new(header, storage);
                body.append(0, Value::number_f64(f64::NAN));
                body.append(1, Value::number_f64(-0.0));
                body.append(2, Value::hole());
                body.append(3, Value::number_i32(7));
                assert!(body.get(0).expect("NaN").as_f64().unwrap().is_nan());
                assert!(
                    body.get(1)
                        .expect("-0")
                        .as_f64()
                        .unwrap()
                        .is_sign_negative()
                );
                assert!(body.get(2).expect("hole").is_hole());
                assert_eq!(body.get(3).expect("seven").as_f64(), Some(7.0));
                assert_eq!(body.kind(), DenseElementKind::HoleyDouble);
            });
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
        interp
            .gc_heap_mut()
            .install_words(slab, (), (), |header, storage, (), ()| {
                let mut body = SlabMut::new(header, storage);
                body.append(0, Value::hole());
                body.append(1, Value::number_i32(2));
                assert_eq!(body.kind(), DenseElementKind::HoleyDouble);
                body.set(0, Value::number_i32(1));
                assert_eq!(body.kind(), DenseElementKind::PackedDouble);
                body.set(1, Value::boolean(true));
                assert_eq!(body.kind(), DenseElementKind::Tagged);
                assert_eq!(body.get(0).and_then(Value::as_f64), Some(1.0));
                assert_eq!(body.get(1), Some(Value::boolean(true)));
            });
    }

    #[test]
    fn widened_slab_traces_a_cell_through_full_collection() {
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        let array = interp
            .alloc_array_from_pending(&mut [1.25, 2.5, 3.75].map(Value::number_f64))
            .expect("numeric array");
        let root = interp.persistent_root_insert(Value::array(array));
        let mut child = interp.alloc_bare_object().expect("child object");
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
