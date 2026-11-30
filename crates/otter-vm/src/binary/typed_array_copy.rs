//! Byte-preserving construction from a typed array of the same element kind.
//!
//! # Contents
//! - A byte snapshot of the source view and allocation of its independent copy.
//!
//! # Invariants
//! - The source is checked for detachment and bounds before its bytes are read.
//! - Source bytes and metadata are captured before any collecting operation;
//!   no source handle or borrowed backing storage survives allocation.
//! - Same-kind copies preserve the exact bytes, including NaN payloads. Shared
//!   sources are read through the buffer's synchronized byte access.
//! - The destination is fixed length and owns independent local storage.
//!
//! # See also
//! - `super` owns constructor overload selection and realm setup.
//! - `crate::binary::array_buffer` owns backing storage and its memory reservation.

use crate::{Interpreter, Value, VmError};

use crate::binary::array_buffer::JsArrayBuffer;
use crate::binary::typed_array::JsTypedArray;

/// Clone the current view's bytes without boxing or coercing its elements.
pub(super) fn copy_same_kind(
    source: JsTypedArray,
    interp: &mut Interpreter,
    external_visit: &mut otter_gc::heap::RootSlotVisitor<'_>,
) -> Result<Value, VmError> {
    let heap = interp.gc_heap();
    if source.is_out_of_bounds(heap) {
        return Err(VmError::TypeMismatch);
    }
    let kind = source.kind();
    let len = source.length(heap);
    let byte_len = super::typed_array_byte_len(interp, len, kind.bytes_per_element())?;
    let offset = source.raw_byte_offset(heap);
    let mut bytes = Vec::new();
    let heap_cap = heap.max_heap_bytes();
    if (heap_cap != 0 && byte_len as u64 > heap_cap) || bytes.try_reserve_exact(byte_len).is_err() {
        return Err(interp.err_range(
            format!("TypedArray allocation of {byte_len} bytes exceeds the available heap").into(),
        ));
    }
    source.buffer(heap).with_bytes(heap, |source_bytes| {
        bytes.extend_from_slice(&source_bytes[offset..offset + byte_len]);
    });

    // The snapshot owns no GC values. Booking its backing storage may collect,
    // and never needs to revisit the source view or its buffer.
    let buffer = JsArrayBuffer::from_bytes_with_roots(bytes, interp.gc_heap_mut(), external_visit)
        .map_err(super::oom_to_vm)?;
    let view =
        JsTypedArray::new(interp.gc_heap_mut(), buffer, kind, 0, len).map_err(super::oom_to_vm)?;
    interp.register_typed_array_realm_proto(view);
    let buffer = view.buffer(interp.gc_heap());
    interp.register_exotic_realm_proto(&Value::array_buffer(buffer));
    Ok(Value::typed_array(view))
}
