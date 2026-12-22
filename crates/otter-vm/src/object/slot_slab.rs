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
//! - The trailing array holds exactly `capacity` words and is initialized to
//!   `Value::undefined()` before the slab becomes observable.
//! - A slab never shrinks in place and never reallocates itself: growth
//!   allocates a larger slab and copies, and the object switches to it by
//!   exactly one handle write.
//! - Words are traced in place, so the collector rewrites the live slot
//!   rather than a copy — the same contract the in-object slots have.
//! - Old space: a backing store lives as long as the object that owns it,
//!   so a semispace copy of one is pure overhead.

use otter_gc::raw::SlotVisitor;

use super::{FieldLayout, FieldLocation};
use crate::Value;

/// Reserved [`otter_gc::Traceable::TYPE_TAG`] for [`SlotSlabBody`].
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
    /// Trailing bytes a slab of `capacity` words needs.
    #[must_use]
    pub fn trailing_bytes(capacity: usize) -> usize {
        FieldLocation::words_bytes(capacity)
    }

    /// Header for a slab of `capacity` words.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: u32::try_from(capacity).expect("slab capacity exceeds u32"),
        }
    }

    /// Words this slab can hold.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.capacity as usize
    }

    /// Base of the trailing word array.
    #[must_use]
    pub fn words_ptr(&self) -> *mut Value {
        // SAFETY: the allocation reserved `trailing_bytes(capacity)`
        // immediately after this header, so the array starts one `Self`
        // past `self` and runs for `capacity` words.
        unsafe {
            (self as *const Self as *mut u8)
                .add(
                    FieldLayout::current().slab_words_byte as usize - otter_gc::header::HEADER_SIZE,
                )
                .cast()
        }
    }

    pub(crate) fn visit_function_ids(&self, visitor: &mut dyn FnMut(u32)) {
        for index in 0..self.capacity() {
            // SAFETY: every capacity word is initialized when the slab is
            // published and remains initialized for its lifetime.
            crate::code_liveness::visit_value(
                unsafe {
                    &*FieldLocation::overflow(u32::try_from(index).expect("slab index exceeds u32"))
                        .word_ptr(self.words_ptr())
                },
                visitor,
            );
        }
    }
}

impl otter_gc::SafeTraceable for SlotSlabBody {
    const IMAGE_TRACE_ONCE: bool = true;
    const TYPE_TAG: u8 = SLOT_SLAB_BODY_TYPE_TAG;

    #[inline]
    fn trace_slots_safe(&mut self, v: &mut SlotVisitor<'_>) {
        let base = self.words_ptr();
        for index in 0..self.capacity() {
            // SAFETY: `index < capacity`, and the array is live for the
            // body's lifetime.
            let word = unsafe {
                FieldLocation::overflow(u32::try_from(index).expect("slab index exceeds u32"))
                    .word_ptr(base)
            };
            // SAFETY: same in-range word as above. `Value` owns the precise
            // cell/immediate discrimination and exposes its embedded moving
            // GC offset directly to the collector.
            unsafe { (*word).trace_value_slot_mut(v) };
        }
    }

    /// The trailing array lives in the heap cell, not in this body, so a
    /// pending copy on the stack has nothing to trace: everything
    /// `trace_slots_safe` walks is storage that does not exist yet.
    fn trace_pending_slots_safe(&mut self, _visitor: &mut SlotVisitor<'_>) {}

    const CONCURRENT_MARKING: bool = true;

    unsafe fn trace_concurrent_snapshot(
        this: *const Self,
        visit: &mut otter_gc::raw::ConcurrentSlotVisitor<'_>,
    ) -> bool {
        // SAFETY: capacity is immutable. Every word was initialized before
        // publication and is replaced only with a complete tagged word.
        unsafe {
            let words = this.add(1).cast::<Value>();
            let capacity = (&raw const (*this).capacity).read() as usize;
            for index in 0..capacity {
                Value::trace_concurrent_slot(words.add(index), visit);
            }
        }
        true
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
    heap: &mut otter_gc::GcHeap,
    capacity: usize,
    external_visit: &mut otter_gc::heap::RootSlotVisitor<'_>,
) -> Result<SlotSlabHandle, otter_gc::OutOfMemory> {
    heap.alloc_variable_with_roots_initialized(
        SlotSlabBody::new(capacity),
        SlotSlabBody::trailing_bytes(capacity),
        external_visit,
        |body| {
            for index in 0..body.capacity() {
                // SAFETY: this allocation reserved exactly `capacity`
                // trailing words; initialization precedes publication.
                unsafe {
                    *FieldLocation::overflow(
                        u32::try_from(index).expect("slab index exceeds u32"),
                    )
                    .word_ptr(body.words_ptr()) = Value::undefined()
                };
            }
        },
    )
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
    heap: &mut otter_gc::GcHeap,
    capacity: usize,
    values: &mut [Value],
    external_visit: &mut otter_gc::heap::RootSlotVisitor<'_>,
) -> Result<SlotSlabHandle, otter_gc::OutOfMemory> {
    debug_assert!(values.len() <= capacity);
    let values_base = values.as_mut_ptr();
    let values_len = values.len();
    let mut visit = |visitor: &mut dyn FnMut(*mut otter_gc::raw::RawGc)| {
        external_visit(visitor);
        for index in 0..values_len {
            // SAFETY: the slice outlives the allocation, and the initialized
            // prefix is exactly `0..values_len`.
            unsafe { (*values_base.add(index)).trace_value_slot_mut(visitor) };
        }
    };
    heap.alloc_variable_with_roots_initialized(
        SlotSlabBody::new(capacity),
        SlotSlabBody::trailing_bytes(capacity),
        &mut visit,
        |body| {
            for index in 0..capacity {
                let value = values.get(index).copied().unwrap_or_else(Value::undefined);
                // SAFETY: `index < capacity`; the cell is unpublished and its
                // trailing array was reserved by this allocation.
                unsafe {
                    *FieldLocation::overflow(
                        u32::try_from(index).expect("slab index exceeds u32"),
                    )
                    .word_ptr(body.words_ptr()) = value
                };
            }
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Interpreter;

    #[test]
    fn a_fresh_slab_is_empty_and_sized() {
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        let slab = alloc_slot_slab(interp.gc_heap_mut(), 12, &mut |_| {}).expect("slab");
        let capacity = interp.gc_heap().read_payload(slab, SlotSlabBody::capacity);
        assert_eq!(capacity, 12);
        for index in 0..capacity {
            let word = interp.gc_heap().read_payload(slab, |body| {
                // SAFETY: index is within the capacity just read.
                unsafe {
                    *FieldLocation::overflow(u32::try_from(index).expect("slab index exceeds u32"))
                        .word_ptr(body.words_ptr())
                }
            });
            assert_eq!(word, Value::undefined(), "word {index} starts empty");
        }
    }

    #[test]
    fn words_round_trip_through_the_trailing_array() {
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        let slab = alloc_slot_slab(interp.gc_heap_mut(), 4, &mut |_| {}).expect("slab");
        interp.gc_heap_mut().with_payload(slab, |body| {
            for index in 0..body.capacity() {
                // SAFETY: index is within the slab's capacity.
                unsafe {
                    *FieldLocation::overflow(
                        u32::try_from(index).expect("slab index exceeds u32"),
                    )
                    .word_ptr(body.words_ptr()) = Value::number_i32(index as i32)
                };
            }
            true
        });
        for index in 0..4usize {
            let word = interp.gc_heap().read_payload(slab, |body| {
                // SAFETY: index is within the slab's capacity.
                unsafe {
                    *FieldLocation::overflow(u32::try_from(index).expect("slab index exceeds u32"))
                        .word_ptr(body.words_ptr())
                }
            });
            assert_eq!(word, Value::number_i32(index as i32));
        }
    }

    #[test]
    fn values_can_be_installed_before_the_slab_is_published() {
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        let mut values = [Value::number_i32(7), Value::number_i32(11)];
        let slab = alloc_slot_slab_with_values(interp.gc_heap_mut(), 4, &mut values, &mut |_| {})
            .expect("slab");
        let words = interp.gc_heap().read_payload(slab, |body| {
            (0..body.capacity())
                .map(|index| {
                    // SAFETY: the iterator is bounded by the slab capacity.
                    unsafe {
                        *FieldLocation::overflow(
                            u32::try_from(index).expect("slab index exceeds u32"),
                        )
                        .word_ptr(body.words_ptr())
                    }
                })
                .collect::<Vec<_>>()
        });
        assert_eq!(words[0], Value::number_i32(7));
        assert_eq!(words[1], Value::number_i32(11));
        assert!(words[2].is_undefined());
        assert!(words[3].is_undefined());
    }
}
