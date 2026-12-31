//! Collector-owned value arrays for bound arguments and native captures.
//!
//! # Contents
//! - [ValueSlabBody] records the length of a fully initialized array.
//! - [slab_from_values] roots pending words for [slab_from_rooted] to publish.
//! - Tests can inspect the initialized prefix under one heap pin.
//! - [with_live_window] lends rooted capture cells to a native call.
//!
//! # Invariants
//! - Only the allocator constructs headers. The aligned trailing array is
//!   part of the same allocation. Pending stack headers have no array.
//! - A native window roots its own slab, checks tenure and borrows only
//!   the initialized cells. No header reference crosses native execution.
//!   Moving collection can rewrite individual cells through a live window.
//!
//! # See also
//! - [crate::bound_function] and [crate::native_function].

use crate::heap_read::RootCurrent as _;
use crate::{Value, ValueWindow};
use otter_gc::heap::{PendingRoots, SharedWord, WordPayload};
use otter_gc::trace::WordTrace;
use otter_gc::{BodyTracer, GcHeap, OutOfMemory};
use std::cell::Cell;

/// Reserved [`otter_gc::SafeTraceable::TYPE_TAG`] for [`ValueSlabBody`].
pub const VALUE_SLAB_BODY_TYPE_TAG: u8 = 0x33;

/// Handle to a complete array.
pub type ValueSlabHandle = otter_gc::Gc<ValueSlabBody>;

/// The length occupies one aligned word before the captured values.
#[repr(C, align(8))]
pub struct ValueSlabBody {
    len: u32,
}

/// Byte offset of the initialized length in a [`ValueSlabBody`]'s payload.
pub const VALUE_SLAB_LEN_OFFSET: usize = std::mem::offset_of!(ValueSlabBody, len);
/// Byte offset of the first value in a [`ValueSlabBody`]'s payload.
pub const VALUE_SLAB_VALUES_OFFSET: usize = std::mem::size_of::<ValueSlabBody>();

const _: () = {
    assert!(VALUE_SLAB_VALUES_OFFSET == 8 && VALUE_SLAB_LEN_OFFSET == 0);
    assert!(size_of::<SharedWord>() == size_of::<Cell<Value>>());
    assert!(align_of::<SharedWord>() == align_of::<Cell<Value>>());
};

impl ValueSlabBody {
    /// Number of captured values.
    #[must_use]
    pub fn len(&self) -> usize {
        self.len as usize
    }

    #[inline]
    fn values<'a>(&self, words: &'a [SharedWord]) -> ValueWindow<'a> {
        ValueWindow::captures(&words[..self.len()])
    }
}

impl WordPayload for ValueSlabBody {
    type Word = SharedWord;
}

impl otter_gc::SafeTraceable for ValueSlabBody {
    otter_gc::image_scalars!(len; words);
    const IMAGE_TRACE_ONCE: bool = true;
    const TYPE_TAG: u8 = VALUE_SLAB_BODY_TYPE_TAG;

    // Pending and installed headers have no outgoing edges.
    fn trace_slots_safe(&mut self, _: &mut BodyTracer<'_>) {}

    const WORD_TRACE: Option<WordTrace<Self>> =
        Some(WordTrace::shared(|body: &Self, storage, visitor, _| {
            for word in &storage[..body.len()] {
                Value::trace_shared_slot(word, visitor);
            }
        }));
}

/// Read under the current pin without exposing writable capture cells.
#[cfg(test)]
pub(crate) fn read<R>(
    heap: &GcHeap,
    slab: ValueSlabHandle,
    visit: impl FnOnce(ValueWindow<'_>) -> R,
) -> R {
    crate::heap_read::inspect(heap, slab, |pin| {
        pin.read_words(|body, storage| visit(body.values(storage)))
    })
}

pub(crate) fn visit_function_ids(
    live: otter_gc::LivePayload<'_>,
    visitor: &mut dyn FnMut(u32),
) -> bool {
    let Some((body, storage)) = live.downcast_words::<ValueSlabBody>() else {
        return false;
    };
    for value in body.values(storage) {
        crate::code_liveness::visit_value(&value, visitor);
    }
    true
}

/// Allocate a slab holding exactly `values`, in order.
///
/// The pending values are rooted across the allocation — they are
/// ordinary `Value`s on the caller's stack, and a collection here would
/// otherwise leave the copies naming pre-move objects. Record each edge
/// against the slab before returning the initialized handle.
///
/// # Errors
/// Propagates [`otter_gc::OutOfMemory`].
pub fn slab_from_values(
    heap: &mut GcHeap,
    values: &mut [Value],
    external_visit: &mut PendingRoots<'_>,
) -> Result<ValueSlabHandle, OutOfMemory> {
    let pending = Cell::from_mut(values).as_slice_of_cells();
    slab_from_rooted(heap, ValueWindow::from_cells(pending), &mut |visitor| {
        external_visit(visitor);
        for cell in pending {
            Value::trace_body_cell(cell, visitor);
        }
    })
}

/// The caller keeps the window traced. The allocator consumes the iterator
/// only after collection, so each read sees the final address.
pub(crate) fn slab_from_rooted(
    heap: &mut GcHeap,
    values: ValueWindow<'_>,
    roots: &mut PendingRoots<'_>,
) -> Result<ValueSlabHandle, OutOfMemory> {
    if values.is_empty() {
        return Ok(ValueSlabHandle::null());
    }
    heap.alloc_old_shared_words(
        ValueSlabBody {
            len: u32::try_from(values.len()).expect("value slab length exceeds u32"),
        },
        roots,
        values.iter().map(|value| value.to_abi_bits()),
    )
}

/// Lend initialized cells across a call, including reentrant collections.
/// The borrow of the heap is over before dispatch and the window lifetime
/// is bounded by this frame's root.
#[inline]
pub(crate) fn with_live_window<'rt, R>(
    ctx: &mut crate::NativeCtx<'rt>,
    slab: ValueSlabHandle,
    use_window: impl for<'call> FnOnce(&mut crate::NativeCtx<'rt>, ValueWindow<'call>) -> R,
) -> R {
    if slab.is_null() {
        return use_window(ctx, ValueWindow::EMPTY);
    }
    let heap = ctx.heap();
    let scope = otter_gc::HandleScope::new(heap.handle_stack());
    let root = scope.local(slab, heap);
    crate::heap_read::with_captures(ctx, &root, |ctx, words| {
        use_window(ctx, ValueWindow::captures(words))
    })
}

#[cfg(test)]
mod tests {
    #![forbid(unsafe_code)]
    use super::*;
    use crate::heap_read::CurrentPayload as _;
    use crate::object::register_gc_traceables;

    #[test]
    fn native_capture_window_reloads_a_moved_child() {
        use crate::{Interpreter, NativeCallInfo, NativeCtx};
        use otter_gc::{EmptyRoots, test_support::OpaqueLeaf};

        let mut vm = Interpreter::new().expect("native call fixture");
        NativeCtx::with_host_context(
            &mut vm,
            NativeCallInfo::call(Value::UNDEFINED),
            None,
            |ctx| {
                let heap = ctx.heap_mut();
                // Keep the child young until the explicit collection inside the window.
                heap.set_gc_stress(0, false);
                let child = heap.alloc(OpaqueLeaf { payload: 317 }).unwrap();
                let mut captures = [Value::function(19), Value::from_cell(child.raw())];
                let slab = slab_from_values(heap, &mut captures, &mut |_| {}).unwrap();
                with_live_window(ctx, slab, |ctx, window| {
                    let tail = window.tail(1).prefix(1);
                    let before = tail.at(0).as_cell::<OpaqueLeaf>().unwrap().offset();
                    ctx.heap_mut().collect_minor(EmptyRoots).unwrap();
                    let current = window.at(1).as_cell::<OpaqueLeaf>().unwrap();
                    assert_ne!(current.offset(), before);
                    assert_eq!(tail.first(), Some(window.at(1)));
                    assert!(window.tail(usize::MAX).is_empty());
                    assert_eq!(
                        window.prefix(1).iter().next_back(),
                        Some(Value::function(19))
                    );
                    assert_eq!(ctx.heap().read_payload(current, |child| child.payload), 317);
                    assert_eq!(window.at(0), Value::function(19));
                });
            },
        );
    }

    #[test]
    fn values_round_trip_through_the_trailing_array() {
        let mut heap = GcHeap::new().expect("fixture heap");
        register_gc_traceables(&mut heap);
        let mut values = [Value::function(3), Value::UNDEFINED, Value::function(7)];
        let slab = slab_from_values(&mut heap, &mut values, &mut |_| {}).unwrap();
        read(&heap, slab, |window| assert!(window.iter().eq(values)));
        assert!(
            slab_from_values(&mut heap, &mut [], &mut |_| {})
                .unwrap()
                .is_null()
        );
    }
}
