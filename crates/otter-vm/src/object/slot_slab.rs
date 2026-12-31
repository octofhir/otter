//! Out-of-line property storage, allocated inside the GC heap.
//!
//! An object permanently keeps its shape-sized prefix in its own cell.
//! Only fields beyond that prefix live in this growable suffix, and
//! where that array lives decides whether the object is self-contained.
//! A `Vec` would put it in malloc memory the collector does not own: the
//! object could not be captured into a page image, a restored copy would
//! alias the original buffer, and the tracer would hand the collector
//! slot addresses outside the heap.
//!
//! So the overflow slab is a GC body with its words in trailing storage
//! in the same cell.
//!
//! # Contents
//!
//! - [`SlotSlabBody`] — capacity header followed by its words.
//! - [`SlotSlabHandle`] — handle type stored by an object body.
//! - [`alloc_slot_slab`] — allocate one, with the caller's roots live
//!   across the allocation.
//! - [`alloc_slot_slab_with_values`] — allocate and seed the live prefix
//!   before publication.
//!
//! # Invariants
//!
//! - Indices are relative to the overflow suffix, never the logical slot zero.
//! - The allocation plan initializes the live prefix and fills spare words
//!   through `capacity` with `Value::undefined()`. The aligned extent is exact.
//! - A slab never shrinks in place and never reallocates itself: growth
//!   allocates a larger slab and copies, and the object switches to it by
//!   exactly one handle write.
//! - Only installed slabs expose the tail as a slice. A pending header
//!   carries no storage and never participates in a tail walk.
//! - Parallel owner and slab scans serialize before borrowing the same words.
//! - Words are traced in place, so the collector rewrites the live slot
//!   rather than a copy — the same contract the in-object slots have.
//! - After publication all individual accesses use complete atomic words.
//! - Old space: a backing store lives as long as the object that owns it,
//!   so a semispace copy of one is pure overhead.

use otter_gc::heap::{PendingRoots, SlabPayload, SlabWriter, WordPayload};
use otter_gc::trace::WordTrace;
use otter_gc::{BodyTracer, GcHeap, InitRead, Local, OutOfMemory};
use std::cell::Cell;

use super::ObjectBody;
use crate::Value;

/// Reserved [`otter_gc::SafeTraceable::TYPE_TAG`] for [`SlotSlabBody`].
pub const SLOT_SLAB_BODY_TYPE_TAG: u8 = 0x31;

/// Handle to an object's out-of-line property slab.
pub type SlotSlabHandle = otter_gc::Gc<SlotSlabBody>;

/// Payload-relative byte offset of a slab's word capacity, baked into the
/// JIT compile snapshot so generated add-transitions can bound-check a slot
/// against the live slab without a runtime call.
pub const SLOT_SLAB_CAPACITY_OFFSET: usize = std::mem::offset_of!(SlotSlabBody, capacity);

/// Payload-relative byte offset of a slab's first word, baked into the JIT
/// compile snapshot so generated code addresses spilled slots from the
/// object's compressed slab handle.
pub const SLOT_SLAB_WORDS_OFFSET: usize = std::mem::size_of::<SlotSlabBody>();

/// Capacity header for an out-of-line property slab. The words follow it
/// in the same cell.
#[repr(C, align(8))]
pub struct SlotSlabBody {
    /// Words the trailing array can hold.
    capacity: u32,
}

impl SlotSlabBody {
    /// Header for a slab of `capacity` words.
    #[must_use]
    fn new(capacity: usize) -> Self {
        Self {
            capacity: u32::try_from(capacity).expect("slab capacity exceeds u32"),
        }
    }

    /// Words this slab can hold.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.capacity as usize
    }
}

impl WordPayload for SlotSlabBody {
    type Word = u64;
}

const _: () = assert!(otter_gc::page::CELL_SIZE == size_of::<u64>());

#[cfg(test)]
pub(super) fn word(pin: &otter_gc::GcRef<'_, SlotSlabBody>, index: usize) -> Value {
    pin.read_words(|_, words| Value::from_abi_bits(words[index]))
}

/// Read the same installed words used by tracing, with no header projection
/// or second lookup during the live-page census.
pub(crate) fn visit_function_ids(
    live: otter_gc::LivePayload<'_>,
    visitor: &mut dyn FnMut(u32),
) -> bool {
    let Some((body, storage)) = live.downcast_words::<SlotSlabBody>() else {
        return false;
    };
    debug_assert_eq!(body.capacity(), storage.len());
    for &bits in storage {
        crate::code_liveness::visit_value(&Value::from_abi_bits(bits), visitor);
    }
    true
}

impl otter_gc::SafeTraceable for SlotSlabBody {
    const PARALLEL_TRACE: Option<otter_gc::trace::ParallelTrace<Self>> =
        Some(otter_gc::trace::ParallelTrace::ENABLED);
    otter_gc::image_scalars!(capacity; words);
    const IMAGE_TRACE_ONCE: bool = true;
    const TYPE_TAG: u8 = SLOT_SLAB_BODY_TYPE_TAG;

    // Pending and installed headers carry no edges.
    fn trace_slots_safe(&mut self, _: &mut BodyTracer<'_>) {}

    const WORD_TRACE: Option<WordTrace<Self>> =
        Some(WordTrace::initialized(Value::trace_tagged_slot));

    const CONCURRENT_MARKING: bool = true;
    // Independent owner and suffix visits take the same lock before projecting slots.
    const LAYOUT_LOCKED: bool = true;

    fn trace_concurrent_snapshot(
        snapshot: otter_gc::trace::ConcurrentSnapshot<'_, Self>,
        visit: &mut otter_gc::raw::ConcurrentSlotVisitor<'_>,
    ) -> bool {
        snapshot.initialized_words(|bits| Value::trace_concurrent_bits(bits, visit))
    }
}

/// All allocation paths fill the exact reservation in old space. A growing
/// object and a prepared prefix are reloaded only after collecting admission.
pub(super) enum SlotInit<'a, 'scope> {
    Values(&'a [Cell<Value>]),
    Grow(&'a Local<'scope, ObjectBody>, usize),
}

/// Opaque input for a property suffix. Only its owner can select a source.
#[doc(hidden)]
pub struct SlotInput<'a, 'scope>(SlotInit<'a, 'scope>);

impl SlabPayload for SlotSlabBody {
    type Slot = std::mem::MaybeUninit<u64>;
    type Input<'a, 'scope: 'a> = SlotInput<'a, 'scope>;

    fn word_count(&self) -> usize {
        self.capacity()
    }

    fn initialize_slab<'a, 'scope: 'a>(
        &mut self,
        input: SlotInput<'a, 'scope>,
        read: InitRead<'_>,
        storage: &mut SlabWriter<'_, Self::Slot>,
    ) {
        match input.0 {
            SlotInit::Values(values) => {
                assert!(values.len() <= self.capacity());
                storage.extend(values.iter().map(|value| value.get().to_abi_bits()));
            }
            SlotInit::Grow(owner, inline) => {
                let (count, [source]) =
                    crate::heap_read::children(read.borrow_local(owner), inline, |body, inline| {
                        (body.slot_count().saturating_sub(inline), [body.slab])
                    });
                if count != 0 {
                    source
                        .expect("live suffix requires a slab")
                        .read_words(|header, words| {
                            assert!(count <= header.capacity());
                            storage.copy(&words[..count]);
                        });
                }
            }
        }
        storage.fill(Value::undefined().to_abi_bits());
    }
}

impl SlotInit<'_, '_> {
    pub(super) fn allocate(
        self,
        heap: &mut GcHeap,
        capacity: usize,
        roots: &mut PendingRoots<'_>,
    ) -> Result<SlotSlabHandle, OutOfMemory> {
        heap.alloc_old_inline_storage(SlotSlabBody::new(capacity), roots, SlotInput(self))
    }
}

/// Allocate a slab that can hold `capacity` words.
///
/// Every word is initialized to `undefined`, so a caller may treat the tail
/// beyond the live length as empty without writing it.
///
/// `external_visit` must yield every root the caller holds: this
/// allocation can collect, and an object waiting to receive the slab is
/// exactly the kind of handle a collection would otherwise move out from
/// under the caller.
///
/// # Errors
/// Propagates [`otter_gc::OutOfMemory`].
pub fn alloc_slot_slab(
    heap: &mut GcHeap,
    capacity: usize,
    external_visit: &mut PendingRoots<'_>,
) -> Result<SlotSlabHandle, OutOfMemory> {
    SlotInit::Values(&[]).allocate(heap, capacity, external_visit)
}

/// Allocate a slab whose visible prefix already contains `values`.
///
/// The caller-owned slice is traced as pending roots if allocation collects.
/// The initializer then copies the collector-rewritten words into their final
/// tail before the allocator performs its publication-time edge scan. No
/// mutator store or per-word write barrier is needed afterward.
///
/// # Errors
/// Propagates [`otter_gc::OutOfMemory`].
pub fn alloc_slot_slab_with_values(
    heap: &mut GcHeap,
    capacity: usize,
    values: &mut [Value],
    external_visit: &mut PendingRoots<'_>,
) -> Result<SlotSlabHandle, OutOfMemory> {
    assert!(values.len() <= capacity);
    let values = Cell::from_mut(values).as_slice_of_cells();
    let mut visit = |visitor: &mut otter_gc::BodyTracer<'_>| {
        external_visit(visitor);
        for value in values {
            Value::trace_body_cell(value, visitor);
        }
    };
    SlotInit::Values(values).allocate(heap, capacity, &mut visit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::heap_read::CurrentPayload as _;
    use crate::object::register_gc_traceables;

    #[test]
    fn a_fresh_slab_is_empty_and_sized() {
        let mut heap = GcHeap::new().expect("fixture heap");
        register_gc_traceables(&mut heap);
        let slab = alloc_slot_slab(&mut heap, 12, &mut |_| {}).expect("slab");
        let capacity = heap.read_payload(slab, SlotSlabBody::capacity);
        assert_eq!(capacity, 12);
        for index in 0..capacity {
            let word = crate::heap_read::inspect(&heap, slab, |pin| word(&pin, index));
            assert_eq!(word, Value::undefined(), "word {index} starts empty");
        }
    }

    #[test]
    fn words_round_trip_through_the_trailing_array() {
        let mut heap = GcHeap::new().expect("fixture heap");
        register_gc_traceables(&mut heap);
        let mut values = std::array::from_fn::<_, 4, _>(|index| Value::number_i32(index as i32));
        let slab =
            alloc_slot_slab_with_values(&mut heap, 4, &mut values, &mut |_| {}).expect("slab");
        for index in 0..4usize {
            let word = crate::heap_read::inspect(&heap, slab, |pin| word(&pin, index));
            assert_eq!(word, Value::number_i32(index as i32));
        }
    }

    #[test]
    fn values_can_be_installed_before_the_slab_is_published() {
        let mut heap = GcHeap::new().expect("fixture heap");
        register_gc_traceables(&mut heap);
        let mut values = [
            Value::number_i32(7),
            Value::number_i32(11),
            Value::function(19),
        ];
        let slab =
            alloc_slot_slab_with_values(&mut heap, 5, &mut values, &mut |_| {}).expect("slab");
        let words = crate::heap_read::inspect(&heap, slab, |pin| {
            std::array::from_fn::<_, 5, _>(|i| word(&pin, i))
        });
        assert_eq!(words[0], Value::number_i32(7));
        assert_eq!(words[1], Value::number_i32(11));
        assert_eq!(words[2], Value::function(19));
        assert!(words[3].is_undefined());
        assert!(words[4].is_undefined());

        let mut ids = Vec::new();
        heap.for_each_live_body(|_, body| {
            visit_function_ids(body, &mut |id| ids.push(id));
        });
        assert_eq!(ids, [19]);
    }
}
