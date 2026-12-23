//! Collector-owned value prefixes for bound arguments, native captures
//! and the shared table of unit strings.
//!
//! # Contents
//! - [ValueSlabBody] stores capacity and initialized length.
//! - [slab_from_values] roots pending words and publishes them together.
//! - [with_live_window] lends rooted capture cells to a native call.
//!
//! # Invariants
//! - Only the allocator constructs headers. The aligned trailing array is
//!   part of the same allocation. Pending stack headers have no array.
//! - Only an exclusive borrow can extend the initialized prefix. Writes
//!   precede publication and the owner records all incoming values.
//! - Old-space addresses remain stable while the owner stays rooted.
//!   Moving collection can rewrite individual cells through a live window.
//!
//! # See also
//! - [crate::bound_function] and [crate::native_function].

use std::cell::Cell;

use otter_gc::BodyTracer;

use crate::Value;

/// Reserved [`otter_gc::SafeTraceable::TYPE_TAG`] for [`ValueSlabBody`].
pub const VALUE_SLAB_BODY_TYPE_TAG: u8 = 0x33;

/// Handle to a published or partially initialized prefix.
pub type ValueSlabHandle = otter_gc::Gc<ValueSlabBody>;

/// Capacity header for the trailing words. The values follow it in
/// the same cell.
///
/// Aligned to 8 so the trailing array of [`Value`] starts on an 8-byte
/// boundary: the header is padded to a full `Value` slot rather than the
/// four bytes the capacity needs, because an unaligned element read is
/// undefined behaviour.
#[repr(C, align(8))]
pub struct ValueSlabBody {
    /// Values the trailing array can hold.
    capacity: u32,
    /// Only these leading values may be read or traced.
    len: u32,
}

/// Byte offset of the initialized length in a [`ValueSlabBody`]'s payload.
pub const VALUE_SLAB_LEN_OFFSET: usize = std::mem::offset_of!(ValueSlabBody, len);
/// Byte offset of the first value in a [`ValueSlabBody`]'s payload.
pub const VALUE_SLAB_VALUES_OFFSET: usize = std::mem::size_of::<ValueSlabBody>();

impl ValueSlabBody {
    /// Trailing bytes a slab of `capacity` values needs.
    #[must_use]
    fn trailing_bytes(capacity: usize) -> usize {
        capacity * std::mem::size_of::<Value>()
    }

    /// Header for an empty slab that can hold `capacity` values.
    #[must_use]
    fn new(capacity: usize) -> Self {
        Self {
            capacity: u32::try_from(capacity).expect("array element capacity exceeds u32"),
            len: 0,
        }
    }

    /// Values initialised so far.
    #[must_use]
    pub fn len(&self) -> usize {
        self.len as usize
    }

    /// Append to the initialized prefix of an installed slab. The caller
    /// owns the write barrier for every copied value.
    fn extend(&mut self, values: &[Value]) {
        let start = self.len();
        let end = start
            .checked_add(values.len())
            .expect("slab length overflow");
        assert!(end <= self.capacity as usize, "slab capacity exceeded");
        // SAFETY: only installed slabs reach this private method. The
        // exclusive destination is disjoint from the input and has room
        // for the entire copy. No callback can see a partial prefix.
        unsafe {
            let dst = std::ptr::from_mut(self).add(1).cast::<Value>().add(start);
            std::ptr::copy_nonoverlapping(values.as_ptr(), dst, values.len());
        }
        self.len = end as u32;
    }

    /// Read-only address of the trailing words in an installed slab.
    pub(crate) fn values_ptr(&self) -> *const Value {
        std::ptr::from_ref(self).wrapping_add(1).cast()
    }

    /// The private constructor creates an empty prefix. Only installed
    /// bodies can publish additional cells through `extend`.
    fn initialized_cells(&self) -> &[Cell<Value>] {
        // SAFETY: the initialized prefix fits in trailing storage. Cell
        // preserves the word layout while allowing collector relocation.
        unsafe { std::slice::from_raw_parts(self.values_ptr().cast(), self.len()) }
    }

    pub(crate) fn get(&self, index: usize) -> Option<Value> {
        self.initialized_cells().get(index).map(Cell::get)
    }

    pub(crate) fn values(&self) -> impl ExactSizeIterator<Item = Value> + '_ {
        self.initialized_cells().iter().map(Cell::get)
    }

    pub(crate) fn visit_function_ids(&self, visitor: &mut dyn FnMut(u32)) {
        for value in self.values() {
            crate::code_liveness::visit_value(&value, visitor);
        }
    }
}

// The trailing values must land on their own alignment, so the header has
// to be a whole number of `Value` slots wide.
const _: () =
    assert!(std::mem::size_of::<ValueSlabBody>().is_multiple_of(std::mem::align_of::<Value>()));

impl otter_gc::SafeTraceable for ValueSlabBody {
    const IMAGE_TRACE_ONCE: bool = true;
    const TYPE_TAG: u8 = VALUE_SLAB_BODY_TYPE_TAG;

    fn trace_slots_safe(&mut self, visitor: &mut BodyTracer<'_>) {
        for cell in self.initialized_cells() {
            Value::trace_body_cell(cell, visitor);
        }
    }

    /// The trailing array lives in the heap cell, not in this body, so a
    /// pending copy on the stack has nothing to trace: everything
    /// `trace_slots_safe` walks is storage that does not exist yet.
    fn trace_pending_slots_safe(&mut self, _visitor: &mut BodyTracer<'_>) {}
}

/// Publish one shared string after its allocation and relocation.
pub(crate) fn append(
    heap: &mut otter_gc::GcHeap,
    slab: ValueSlabHandle,
    index: usize,
    value: Value,
) {
    heap.with_payload(slab, |body| {
        assert_eq!(index, body.len());
        body.extend(std::slice::from_ref(&value));
    });
    heap.record_write(slab, &value);
}

/// Allocate an empty slab that can hold `capacity` values.
///
/// The slab starts with `len` zero, so nothing is traced until the
/// caller writes values and publishes the length.
///
/// `external_visit` must yield every root the caller holds: this
/// allocation can collect, and an array waiting to receive the slab is
/// exactly the kind of handle a collection would otherwise move out from
/// under the caller.
///
/// # Errors
/// Propagates [`otter_gc::OutOfMemory`].
pub fn alloc_value_slab(
    heap: &mut otter_gc::GcHeap,
    capacity: usize,
    external_visit: &mut otter_gc::heap::PendingRoots<'_>,
) -> Result<ValueSlabHandle, otter_gc::OutOfMemory> {
    heap.alloc_variable_with_roots(
        ValueSlabBody::new(capacity),
        ValueSlabBody::trailing_bytes(capacity),
        external_visit,
    )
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
    heap: &mut otter_gc::GcHeap,
    values: &mut [Value],
    external_visit: &mut otter_gc::heap::PendingRoots<'_>,
) -> Result<ValueSlabHandle, otter_gc::OutOfMemory> {
    if values.is_empty() {
        return Ok(ValueSlabHandle::null());
    }
    let count = values.len();
    let slab = alloc_value_slab(heap, count, &mut |visitor| {
        external_visit(visitor);
        for value in values.iter_mut() {
            value.trace_body(visitor);
        }
    })?;
    heap.with_payload(slab, |body| body.extend(values));
    for value in values.iter() {
        heap.record_write(slab, value);
    }
    Ok(slab)
}

/// Lend initialized capture cells only for the duration of a call.
///
/// # Safety
/// Keep the slab rooted for the entire callback. Its initialized prefix
/// must remain in place and may only be rewritten by the collector.
pub(crate) unsafe fn with_live_window<R>(
    slab: ValueSlabHandle,
    use_window: impl for<'call> FnOnce(crate::ValueWindow<'call>) -> R,
) -> R {
    if slab.is_null() {
        return use_window(crate::ValueWindow::EMPTY);
    }
    // SAFETY: the owner roots the old-space slab throughout the callback.
    // Only borrow the prefix across the call, never the header itself.
    let cells =
        unsafe { (&*slab.as_header_ptr().add(1).cast::<ValueSlabBody>()).initialized_cells() };
    use_window(crate::ValueWindow::from_cells(cells))
}

#[cfg(test)]
mod tests {
    #![forbid(unsafe_code)]
    use super::*;
    use crate::Interpreter;

    #[test]
    fn a_fresh_slab_is_empty_and_sized() {
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        let slab = alloc_value_slab(interp.gc_heap_mut(), 8, &mut |_| {}).expect("slab");
        assert_eq!(interp.gc_heap().read_payload(slab, |body| body.capacity), 8);
        assert_eq!(interp.gc_heap().read_payload(slab, ValueSlabBody::len), 0);
    }

    #[test]
    fn values_round_trip_through_the_trailing_array() {
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        let slab = alloc_value_slab(interp.gc_heap_mut(), 4, &mut |_| {}).expect("slab");
        for index in 0..4 {
            let value = Value::number(crate::number::NumberValue::Double(index as f64));
            append(interp.gc_heap_mut(), slab, index, value);
            interp.gc_heap().read_payload(slab, |body| {
                assert_eq!(body.len(), index + 1);
                assert_eq!(
                    body.get(index).unwrap().as_number().unwrap().as_f64(),
                    index as f64
                );
                assert!(body.get(index + 1).is_none());
            });
        }
        let overflow = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            append(interp.gc_heap_mut(), slab, 4, Value::UNDEFINED);
        }));
        assert!(overflow.is_err());
        assert_eq!(interp.gc_heap().read_payload(slab, ValueSlabBody::len), 4);
    }
}
