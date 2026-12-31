//! Typed-array allocation and element conversion.
//!
//! # Contents
//! - Typed views over binary backing stores.
//! - [ViewRequest] carries validated inputs from native and species callers.
//!
//! # Invariants
//! - Typed array inputs remain in the caller's handle scope. Each conversion
//!   result is rooted before reading another element or reserving backing bytes.
//! - Same-kind typed-array construction snapshots source bytes before allocation;
//!   cross-kind construction retains element conversion.
//!
//! # See also
//! - <https://tc39.es/ecma262/#sec-arraybuffer-constructor>
//! - <https://tc39.es/ecma262/#sec-dataview-constructor>
//! - <https://tc39.es/ecma262/#sec-typedarray-constructors>

#![forbid(unsafe_code)]

use crate::oom_to_vm;
use crate::{Value, VmError};

use super::array_buffer::JsArrayBuffer;

use super::typed_array::{JsTypedArray, TypedArrayKind};

#[path = "typed_array_copy.rs"]
mod typed_array_copy;

/// The intrinsic length and buffer overloads also back TypedArraySpeciesCreate.
/// The byte offset has already passed the alignment check before length
/// coercion. A missing length is distinct from a fixed zero-length view.
pub(crate) enum ViewRequest<'s> {
    Length(usize),
    Buffer {
        buffer: crate::Local<'s>,
        byte_offset: usize,
        length: Option<usize>,
    },
}

impl ViewRequest<'_> {
    pub(crate) fn allocate(
        self,
        kind: TypedArrayKind,
        vm: &mut crate::Interpreter,
    ) -> Result<JsTypedArray, VmError> {
        match self {
            Self::Length(length) => new_zeroed_typed_array(kind, length, vm),
            Self::Buffer {
                buffer,
                byte_offset,
                length,
            } => {
                let buffer = vm
                    .escape_scoped(buffer)
                    .as_array_buffer()
                    .ok_or(VmError::InvalidOperand)?;
                view_of_buffer(kind, buffer, byte_offset, length, vm)
            }
        }
    }
}

fn register_view(interp: &mut crate::Interpreter, view: JsTypedArray) -> JsTypedArray {
    interp.register_typed_array_realm_proto(view);
    if interp.active_realm_id == 0
        && let Some(prototype) = interp.realm_intrinsics().get(
            crate::realm_intrinsics::Intrinsic::typed_array_prototype(view.kind()),
        )
    {
        view.prove_default_lookup_start(&mut interp.gc_heap, prototype);
    }
    view
}

fn register_fresh_buffer(interp: &mut crate::Interpreter, view: JsTypedArray) -> JsTypedArray {
    let buffer = view.buffer(interp.gc_heap());
    interp.register_exotic_realm_proto(&Value::array_buffer(buffer));
    register_view(interp, view)
}

fn typed_array_byte_len(
    interp: &crate::Interpreter,
    len: usize,
    bpe: usize,
) -> Result<usize, VmError> {
    len.checked_mul(bpe)
        .ok_or_else(|| interp.err_range(("TypedArray byte length overflow".to_string()).into()))
}

const MAX_TYPED_ARRAY_BYTE_LENGTH: usize = 0x7fff_ffff;

fn new_zeroed_typed_array(
    kind: TypedArrayKind,
    len: usize,
    interp: &mut crate::Interpreter,
) -> Result<JsTypedArray, VmError> {
    let byte_len = typed_array_byte_len(interp, len, kind.bytes_per_element())?;
    if byte_len > MAX_TYPED_ARRAY_BYTE_LENGTH {
        return Err(interp.err_coded(
            crate::ErrorKind::RangeError,
            "",
            format!("Invalid typed array length: {len}"),
        ));
    }
    let allocated = JsArrayBuffer::try_new_with_roots(byte_len, interp.gc_heap_mut(), &mut |_| {})
        .map_err(oom_to_vm)?;
    let new_buf = allocated.ok_or_else(|| {
        interp.err_range(
            (format!("TypedArray allocation of {byte_len} bytes exceeds the available heap"))
                .into(),
        )
    })?;
    let view = JsTypedArray::new(interp.gc_heap_mut(), new_buf, kind, 0, len).map_err(oom_to_vm)?;
    Ok(register_fresh_buffer(interp, view))
}

fn view_of_buffer(
    kind: TypedArrayKind,
    buf: JsArrayBuffer,
    byte_offset: usize,
    requested: Option<usize>,
    vm: &mut crate::Interpreter,
) -> Result<JsTypedArray, VmError> {
    let bpe = kind.bytes_per_element();
    debug_assert!(byte_offset.is_multiple_of(bpe));
    let heap = vm.gc_heap();
    if buf.is_detached(heap) {
        return Err(VmError::TypeMismatch);
    }
    let Some(remaining) = buf.byte_length(heap).checked_sub(byte_offset) else {
        return Err(vm.err_range("start offset is outside the bounds of the buffer".into()));
    };
    let tracking = requested.is_none() && (buf.is_resizable(heap) || buf.is_growable(heap));
    let length = match requested {
        Some(n) if n > remaining / bpe => {
            return Err(vm.err_range("invalid typed array length".into()));
        }
        Some(n) => n,
        None if !tracking && !remaining.is_multiple_of(bpe) => {
            return Err(vm.err_range(
                format!("buffer length minus the offset must be a multiple of {bpe}").into(),
            ));
        }
        None => remaining / bpe,
    };
    let view =
        JsTypedArray::new_with_extent(vm.gc_heap_mut(), buf, kind, byte_offset, length, tracking)
            .map_err(oom_to_vm)?;
    Ok(register_view(vm, view))
}

/// Element conversion was completed by the iterator or array-like reader.
/// Reload handles after allocation and write directly to the destination.
pub(crate) fn typed_array_from_handles(
    kind: TypedArrayKind,
    values: &[crate::Local<'_>],
    vm: &mut crate::Interpreter,
) -> Result<JsTypedArray, VmError> {
    let view = new_zeroed_typed_array(kind, values.len(), vm)?;
    for (index, &handle) in values.iter().enumerate() {
        let value = vm.escape_scoped(handle);
        view.set(vm.gc_heap_mut(), index, &value);
    }
    Ok(view)
}

pub(crate) fn typed_array_from_view(
    kind: TypedArrayKind,
    source: crate::Local<'_>,
    vm: &mut crate::Interpreter,
) -> Result<JsTypedArray, VmError> {
    let src = vm
        .escape_scoped(source)
        .as_typed_array(vm.gc_heap())
        .ok_or(VmError::InvalidOperand)?;
    if src.kind() == kind {
        return typed_array_copy::copy_same_kind(src, vm);
    }
    if src.is_out_of_bounds(vm.gc_heap()) || src.kind().is_bigint() != kind.is_bigint() {
        return Err(VmError::TypeMismatch);
    }
    let len = src.length(vm.gc_heap());
    let dest = new_zeroed_typed_array(kind, len, vm)?;
    let src = vm
        .escape_scoped(source)
        .as_typed_array(vm.gc_heap())
        .ok_or(VmError::InvalidOperand)?;
    // Signed and unsigned BigInt views keep the same low 64 bits. Number
    // views use the ordinary element conversion. Neither case allocates.
    for index in 0..len {
        let bits = src
            .element_bits(vm.gc_heap(), index)
            .ok_or(VmError::InvalidOperand)?;
        if let Some(number) = src.kind().decode_number(bits) {
            dest.set(vm.gc_heap_mut(), index, &Value::number(number));
        } else {
            dest.set_element_bits(vm.gc_heap_mut(), index, bits);
        }
    }
    Ok(dest)
}

/// §6.2.10 SetValueFromBuffer's element-type conversion gates: a
/// BigInt array rejects Number inputs and vice versa per §10.4.5.14.
pub fn coerce_element_for_store(
    gc_heap: &mut otter_gc::GcHeap,
    kind: TypedArrayKind,
    value: &Value,
) -> Result<Value, VmError> {
    if kind.is_bigint() {
        if value.is_big_int() {
            Ok(*value)
        } else if let Some(b) = value.as_boolean() {
            let n = if b { 1 } else { 0 };
            Ok(Value::big_int(
                crate::bigint::BigIntValue::from_i32(gc_heap, n).map_err(oom_to_vm)?,
            ))
        } else if value.is_number() {
            Err(VmError::TypeMismatch)
        } else if let Some(s) = value.as_string(gc_heap) {
            let text = s.to_lossy_string(gc_heap);
            match crate::bigint::BigIntValue::from_decimal(gc_heap, text.trim()) {
                Some(Ok(b)) => Ok(Value::big_int(b)),
                Some(Err(e)) => Err(oom_to_vm(e)),
                None => Err(VmError::TypeMismatch),
            }
        } else {
            Err(VmError::TypeMismatch)
        }
    } else if value.is_big_int() {
        Err(VmError::TypeMismatch)
    } else if value.is_symbol() {
        // §7.1.4 ToNumber(Symbol) is a TypeError; a Symbol element
        // stored into a numeric TypedArray must throw rather than
        // silently coercing to a number.
        Err(VmError::TypeMismatch)
    } else {
        Ok(*value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::heap_read::CurrentPayload as _;

    #[test]
    fn array_buffer_constructor_with_roots_accounts_backing_store() {
        let mut interp = crate::Interpreter::with_string_heap_cap(1024 * 1024)
            .expect("fixture interpreter bootstrap");
        let mut external_visit = |_visitor: &mut otter_gc::BodyTracer<'_>| {};

        let before = interp.gc_heap().tracked_bytes();
        let buffer =
            JsArrayBuffer::try_new_with_roots(64, interp.gc_heap_mut(), &mut external_visit)
                .expect("allocation")
                .expect("array buffer");
        assert!(!buffer.is_shared());
        // `tracked_bytes` is heap-allocated payload + external
        // reservations; the GC body adds its own header/payload
        // overhead on top of the 64-byte backing store.
        let after = interp.gc_heap().tracked_bytes();
        assert!(after - before >= 64);
        // The backing store stays accounted until the GC body that
        // owns the `ExternalMemory` token is collected. After full
        // GC, the external reservation is released even if the
        // body's own heap page is retained.
        interp
            .gc_heap_mut()
            .collect_full(&mut |_| {})
            .expect("full GC");
        assert!(interp.gc_heap().tracked_bytes() <= after - 64);
    }

    #[test]
    fn typed_array_constructor_accounts_backing_store() {
        let mut interp = crate::Interpreter::with_string_heap_cap(1024 * 1024)
            .expect("fixture interpreter bootstrap");
        let before = interp.gc_heap().tracked_bytes();
        let view = ViewRequest::Length(4)
            .allocate(TypedArrayKind::Int16, &mut interp)
            .expect("typed array");
        assert_eq!(view.length(interp.gc_heap()), 4);
        let after = interp.gc_heap().tracked_bytes();
        assert!(after - before >= 8);
        interp
            .gc_heap_mut()
            .collect_full(&mut |_| {})
            .expect("full GC");
        assert!(interp.gc_heap().tracked_bytes() <= after - 8);
    }

    #[test]
    fn shared_array_buffer_constructor_uses_rooted_dispatch_boundary() {
        let mut interp = crate::Interpreter::with_string_heap_cap(1024 * 1024)
            .expect("fixture interpreter bootstrap");
        let mut pending =
            crate::object::alloc_fixture_object_with_roots(interp.gc_heap_mut(), &mut |_| {})
                .unwrap();
        let before = pending;
        // Leave exactly enough room for the backing store. The wrapper
        // must collect, and only its caller keeps the pending object alive.
        let heap = interp.gc_heap_mut();
        let reserved = heap.max_heap_bytes() - heap.tracked_bytes() - 64;
        heap.reserve_bytes(reserved).unwrap();
        let mut external_visit = |visitor: &mut otter_gc::BodyTracer<'_>| {
            visitor.handle(&mut pending);
        };

        let buffer = JsArrayBuffer::try_new_shared_with_roots(
            64,
            None,
            interp.gc_heap_mut(),
            &mut external_visit,
        )
        .expect("allocation")
        .expect("shared array buffer");
        interp.gc_heap_mut().release_bytes(reserved);
        assert_ne!(pending, before);
        interp.gc_heap().read_payload(pending, |_| ());
        assert!(buffer.is_shared());
        assert_eq!(
            buffer.shared_external_bytes_for_test(interp.gc_heap()),
            Some(64)
        );
        let after = interp.gc_heap().tracked_bytes();
        assert!(after >= 64);
        // `buffer` is a `Copy` GC handle; the body it points at is
        // unreachable from any root, so a full GC collects it and
        // releases the external reservation.
        interp
            .gc_heap_mut()
            .collect_full(&mut |_| {})
            .expect("full GC");
        assert!(interp.gc_heap().tracked_bytes() <= after - 64);
    }

    #[test]
    fn shared_array_buffer_growable_accounts_max_backing_store() {
        let mut interp = crate::Interpreter::with_string_heap_cap(1024 * 1024)
            .expect("fixture interpreter bootstrap");
        let before = interp.gc_heap().tracked_bytes();
        let buffer = JsArrayBuffer::try_new_shared_with_roots(
            64,
            Some(128),
            interp.gc_heap_mut(),
            &mut |_| {},
        )
        .expect("allocation")
        .expect("shared array buffer");
        assert!(buffer.is_shared());
        assert!(buffer.is_growable(interp.gc_heap()));
        assert_eq!(
            buffer.shared_external_bytes_for_test(interp.gc_heap()),
            Some(128)
        );
        let after = interp.gc_heap().tracked_bytes();
        assert!(after - before >= 128);
        interp
            .gc_heap_mut()
            .collect_full(&mut |_| {})
            .expect("full GC");
        assert!(interp.gc_heap().tracked_bytes() <= after - 128);
    }
}
