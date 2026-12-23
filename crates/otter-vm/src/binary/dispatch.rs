//! Constructor and static-method dispatchers for the three binary
//! opcodes — `Op::ArrayBufferCall`, `Op::DataViewCall`,
//! `Op::TypedArrayCall`.
//!
//! Each dispatcher uses the empty-name sentinel to mean "constructor"
//! (matches the existing `Op::DateCall` / `Op::BigIntCall` shape).
//! The TypedArray entry takes an additional `kind` parameter encoding
//! which of the eleven concrete classes was called.
//!
//! # Contents
//! - Root-aware constructors and static binary-data builtin dispatch.
//! - Typed-array argument classification, coercion, and same-kind byte copies.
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

use crate::ValueWindow;
use crate::{Value, VmError};

use super::array_buffer::JsArrayBuffer;
use super::data_view::JsDataView;
use super::to_index;
use super::typed_array::{JsTypedArray, TypedArrayKind};

#[path = "typed_array_copy.rs"]
mod typed_array_copy;

/// Map a `to_index` failure to a spec-correct completion. §7.1.22
/// `ToIndex` throws **RangeError** on negative integers and on values
/// above 2^53-1, but the underlying `ToNumber` step (§7.1.4) throws
/// **TypeError** for `Symbol` and `BigInt` operands. The shared
/// `to_index` helper collapses both outcomes to `None`; this wrapper
/// recovers the spec error class from the original value.
fn to_index_error(interp: &crate::Interpreter, value: &Value, what: &str) -> VmError {
    if value.is_symbol() || value.is_big_int() {
        interp.err_type((format!("Cannot convert {what} to a number")).into())
    } else {
        interp.err_range((format!("Invalid {what}")).into())
    }
}

// =========================================================================
// ArrayBuffer
// =========================================================================

/// Dispatch `ArrayBuffer(...)` ([`ArrayBufferMethod::Construct`]) /
/// `ArrayBuffer.<method>(...)` via the typed [`ArrayBufferMethod`].
///
/// # See also
/// - <https://tc39.es/ecma262/#sec-arraybuffer-constructor>
pub fn array_buffer_call(
    method: otter_bytecode::method_id::ArrayBufferMethod,
    args: ValueWindow<'_>,
    interp: &crate::Interpreter,
) -> Result<Value, VmError> {
    use otter_bytecode::method_id::ArrayBufferMethod as M;
    match method {
        M::Construct => Err(interp
            .err_type(("ArrayBuffer construction requires rooted dispatch".to_string()).into())),
        // §25.1.3.1 ArrayBuffer.isView(arg) — returns `true` when
        // arg is a TypedArray or DataView.
        M::IsView => {
            let v = args.argument(0);
            Ok(Value::boolean(v.is_typed_array() || v.is_data_view()))
        }
    }
}

/// Root-aware ArrayBuffer dispatcher for active VM/native constructor paths
/// that can expose live roots while reserving off-heap backing storage.
pub fn array_buffer_call_with_roots(
    method: otter_bytecode::method_id::ArrayBufferMethod,
    args: ValueWindow<'_>,
    interp: &mut crate::Interpreter,
    external_visit: &mut otter_gc::heap::PendingRoots<'_>,
) -> Result<Value, VmError> {
    use otter_bytecode::method_id::ArrayBufferMethod as M;
    match method {
        M::Construct => {
            let length = match args.first() {
                None => 0u64,
                Some(v) if v.is_undefined() => 0u64,
                Some(v) => to_index(&v, interp.gc_heap_mut())
                    .ok_or_else(|| to_index_error(interp, &v, "ArrayBuffer length"))?,
            };
            let max_byte_length = match args.get(1) {
                None => None,
                Some(v) if v.is_undefined() => None,
                Some(opts) if opts.as_object().is_some() => {
                    let opts = opts.as_object().expect("checked object");
                    crate::object::get(opts, interp.gc_heap_mut(), "maxByteLength")
                        .filter(|value| !value.is_undefined())
                        .map(|value| {
                            to_index(&value, interp.gc_heap_mut()).ok_or_else(|| {
                                to_index_error(interp, &value, "ArrayBuffer maxByteLength")
                            })
                        })
                        .transpose()?
                }
                Some(v) => Some(
                    to_index(&v, interp.gc_heap_mut())
                        .ok_or_else(|| to_index_error(interp, &v, "ArrayBuffer maxByteLength"))?,
                ),
            };
            let len = length as usize;
            let buf =
                match max_byte_length {
                    Some(max) => {
                        let max = max as usize;
                        if max < len {
                            return Err(interp.err_range(
                                ("ArrayBuffer maxByteLength is smaller than byteLength"
                                    .to_string())
                                .into(),
                            ));
                        }
                        let allocated = JsArrayBuffer::new_resizable_with_roots(
                            len,
                            max,
                            interp.gc_heap_mut(),
                            external_visit,
                        )
                        .map_err(oom_to_vm)?;
                        allocated.ok_or_else(|| {
                            interp.err_range((format!(
                                "ArrayBuffer allocation of {max} bytes exceeds the available heap"
                            ))
                            .into())
                        })?
                    }
                    None => {
                        let allocated = JsArrayBuffer::try_new_with_roots(
                            len,
                            interp.gc_heap_mut(),
                            external_visit,
                        )
                        .map_err(oom_to_vm)?;
                        allocated.ok_or_else(|| {
                            interp.err_range((format!(
                            "ArrayBuffer allocation of {len} bytes exceeds the available heap"
                        ))
                        .into())
                        })?
                    }
                };
            Ok(Value::array_buffer(buf))
        }
        M::IsView => {
            let v = args.argument(0);
            Ok(Value::boolean(v.is_typed_array() || v.is_data_view()))
        }
    }
}

/// Root-aware dispatch for `new SharedArrayBuffer(length [, options])` per
/// §25.2.1. Only the `maxByteLength` option (growable SAB) is honoured;
/// arbitrary key options are ignored.
///
/// # See also
/// - <https://tc39.es/ecma262/#sec-sharedarraybuffer-constructor>
pub fn shared_array_buffer_call_with_roots(
    method: otter_bytecode::method_id::SharedArrayBufferMethod,
    args: ValueWindow<'_>,
    interp: &mut crate::Interpreter,
    external_visit: &mut otter_gc::heap::PendingRoots<'_>,
) -> Result<Value, VmError> {
    use otter_bytecode::method_id::SharedArrayBufferMethod as M;
    match method {
        M::Construct => {
            let length = match args.first() {
                None => 0u64,
                Some(v) if v.is_undefined() => 0u64,
                Some(v) => to_index(&v, interp.gc_heap_mut())
                    .ok_or_else(|| to_index_error(interp, &v, "SharedArrayBuffer length"))?,
            };
            let max_byte_length = match args.get(1) {
                None => None,
                Some(v) if v.is_undefined() => None,
                Some(opts) if opts.as_object().is_some() => {
                    let opts = opts.as_object().expect("checked object");
                    crate::object::get(opts, interp.gc_heap_mut(), "maxByteLength")
                        .filter(|value| !value.is_undefined())
                        .map(|value| {
                            to_index(&value, interp.gc_heap_mut()).ok_or_else(|| {
                                to_index_error(interp, &value, "SharedArrayBuffer maxByteLength")
                            })
                        })
                        .transpose()?
                }
                Some(v) => Some(to_index(&v, interp.gc_heap_mut()).ok_or_else(|| {
                    to_index_error(interp, &v, "SharedArrayBuffer maxByteLength")
                })?),
            };
            let len = length as usize;
            let buf = match max_byte_length {
                Some(max) => {
                    let max = max as usize;
                    if max < len {
                        return Err(interp.err_range(
                            ("SharedArrayBuffer maxByteLength is smaller than byteLength"
                                .to_string())
                            .into(),
                        ));
                    }
                    let allocated = JsArrayBuffer::new_shared_growable_with_roots(
                        len,
                        max,
                        interp.gc_heap_mut(),
                        external_visit,
                    )
                    .map_err(oom_to_vm)?;
                    allocated.ok_or_else(|| {
                        interp.err_range(( format!(
                            "SharedArrayBuffer allocation of {max} bytes exceeds the available heap"
                        )).into())
                    })?
                }
                None => {
                    let allocated = JsArrayBuffer::try_new_shared_with_roots(
                        len,
                        interp.gc_heap_mut(),
                        external_visit,
                    )
                    .map_err(oom_to_vm)?;
                    allocated.ok_or_else(|| {
                        interp.err_range((format!(
                            "SharedArrayBuffer allocation of {len} bytes exceeds the available heap"
                        ))
                        .into())
                    })?
                }
            };
            Ok(Value::array_buffer(buf))
        }
    }
}

// =========================================================================
// DataView
// =========================================================================

/// Dispatch `new DataView(buffer, byteOffset?, byteLength?)` via
/// the typed [`DataViewMethod`].
///
/// # See also
/// - <https://tc39.es/ecma262/#sec-dataview-buffer-byteoffset-bytelength>
pub fn data_view_call(
    method: otter_bytecode::method_id::DataViewMethod,
    args: ValueWindow<'_>,
    gc_heap: &mut otter_gc::GcHeap,
) -> Result<Value, VmError> {
    use otter_bytecode::method_id::DataViewMethod as M;
    match method {
        M::Construct => {
            let buffer = args
                .first()
                .and_then(|v| v.as_array_buffer())
                .ok_or(VmError::TypeMismatch)?;
            if buffer.is_detached(gc_heap) {
                return Err(VmError::TypeMismatch);
            }
            let buffer_byte_length = buffer.byte_length(gc_heap);
            let byte_offset = match args.get(1) {
                None => 0u64,
                Some(v) if v.is_undefined() => 0u64,
                Some(v) => to_index(&v, gc_heap).ok_or(VmError::TypeMismatch)?,
            } as usize;
            if byte_offset > buffer_byte_length {
                return Err(VmError::TypeMismatch);
            }
            let length_absent =
                args.get(2).is_none() || args.get(2).is_some_and(|v| v.is_undefined());
            let byte_length = match args.get(2) {
                None => buffer_byte_length - byte_offset,
                Some(v) if v.is_undefined() => buffer_byte_length - byte_offset,
                Some(v) => {
                    let n = to_index(&v, gc_heap).ok_or(VmError::TypeMismatch)? as usize;
                    if byte_offset + n > buffer_byte_length {
                        return Err(VmError::TypeMismatch);
                    }
                    n
                }
            };
            let view =
                JsDataView::new(gc_heap, buffer, byte_offset, byte_length).map_err(oom_to_vm)?;
            // §25.3.4.1 — an absent byteLength over a length-resizable
            // buffer (resizable ArrayBuffer or growable SharedArrayBuffer)
            // makes the view length-tracking (AUTO).
            if length_absent && (buffer.is_resizable(gc_heap) || buffer.is_growable(gc_heap)) {
                view.set_length_tracking(gc_heap);
            }
            Ok(Value::data_view(view))
        }
    }
}

// =========================================================================
// TypedArray
// =========================================================================

/// Construct a typed view from the caller's live argument handles.
pub(crate) fn construct_typed_array(
    kind: TypedArrayKind,
    args: &[crate::Local<'_>],
    interp: &mut crate::Interpreter,
) -> Result<Value, VmError> {
    let created = construct_view(kind, args, interp)?;
    // A fresh view on the default realm's prototype for its kind starts its
    // named lookups there.
    if interp.active_realm_id == 0
        && let Some(view) = created.as_typed_array(&interp.gc_heap)
        && let Some(prototype) =
            interp
                .realm_intrinsics
                .get(crate::realm_intrinsics::Intrinsic::typed_array_prototype(
                    view.kind(),
                ))
    {
        view.prove_default_lookup_start(&mut interp.gc_heap, prototype);
    }
    Ok(created)
}

fn oom_to_vm(err: otter_gc::OutOfMemory) -> VmError {
    VmError::OutOfMemory {
        requested_bytes: err.requested_bytes(),
        heap_limit_bytes: err.heap_limit_bytes(),
    }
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

pub(crate) fn typed_array_from_handles(
    kind: TypedArrayKind,
    values: &[crate::Local<'_>],
    interp: &mut crate::Interpreter,
) -> Result<Value, VmError> {
    let bpe = kind.bytes_per_element();
    let byte_len = typed_array_byte_len(interp, values.len(), bpe)?;
    let allocated = JsArrayBuffer::try_new_with_roots(byte_len, interp.gc_heap_mut(), &mut |_| {})
        .map_err(oom_to_vm)?;
    let new_buf = allocated.ok_or_else(|| {
        interp.err_range(
            (format!("TypedArray allocation of {byte_len} bytes exceeds the available heap"))
                .into(),
        )
    })?;
    // Reload each element after external memory reservation, which may collect.
    let mut encoded = vec![0u8; byte_len];
    for (slot, value) in encoded.chunks_exact_mut(bpe).zip(values) {
        let bits = kind.encode_bits(interp.gc_heap(), &interp.escape_scoped(*value));
        slot.copy_from_slice(&bits.to_le_bytes()[..bpe]);
    }
    new_buf.with_bytes_mut(interp.gc_heap_mut(), |bytes| {
        bytes.copy_from_slice(&encoded)
    });
    let view = JsTypedArray::new(interp.gc_heap_mut(), new_buf, kind, 0, values.len())
        .map_err(oom_to_vm)?;
    interp.register_typed_array_realm_proto(view);
    interp.register_exotic_realm_proto(&Value::array_buffer(new_buf));
    Ok(Value::typed_array(view))
}

fn new_zeroed_typed_array(
    kind: TypedArrayKind,
    len: usize,
    interp: &mut crate::Interpreter,
) -> Result<Value, VmError> {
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
    interp.register_typed_array_realm_proto(view);
    interp.register_exotic_realm_proto(&Value::array_buffer(new_buf));
    Ok(Value::typed_array(view))
}

fn construct_view(
    kind: TypedArrayKind,
    args: &[crate::Local<'_>],
    interp: &mut crate::Interpreter,
) -> Result<Value, VmError> {
    let bpe = kind.bytes_per_element();
    let Some(&source) = args.first() else {
        return new_zeroed_typed_array(kind, 0, interp);
    };
    let first = interp.escape_scoped(source);
    if first.is_undefined() {
        return new_zeroed_typed_array(kind, 0, interp);
    }
    if let Some(buf) = first.as_array_buffer() {
        // §23.2.5.1.5 InitializeTypedArrayFromArrayBuffer, in order:
        // ToIndex(byteOffset), the alignment RangeError, ToIndex(length),
        // and only then the detached-buffer TypeError. Alignment and
        // bounds failures are RangeErrors (TypeError is reserved for the
        // Symbol / BigInt ToNumber failures `to_index_error`
        // distinguishes).
        let byte_offset = match args.get(1).map(|v| interp.escape_scoped(*v)).as_ref() {
            None => 0u64,
            Some(v) if v.is_undefined() => 0u64,
            Some(v) => to_index(v, interp.gc_heap_mut())
                .ok_or_else(|| to_index_error(interp, v, "byteOffset"))?,
        } as usize;
        if !byte_offset.is_multiple_of(bpe) {
            return Err(
                interp.err_range((format!("start offset must be a multiple of {bpe}")).into())
            );
        }
        let requested_length: Option<usize> =
            match args.get(2).map(|v| interp.escape_scoped(*v)).as_ref() {
                None => None,
                Some(v) if v.is_undefined() => None,
                Some(v) => Some(
                    to_index(v, interp.gc_heap_mut())
                        .ok_or_else(|| to_index_error(interp, v, "length"))?
                        as usize,
                ),
            };
        if buf.is_detached(interp.gc_heap()) {
            return Err(VmError::TypeMismatch);
        }
        let buf_len = buf.byte_length(interp.gc_heap());
        if byte_offset > buf_len {
            return Err(interp.err_range(
                ("start offset is outside the bounds of the buffer".to_string()).into(),
            ));
        }
        let length = match requested_length {
            None => {
                let remaining = buf_len - byte_offset;
                // §23.2.5.1 — the multiple-of-elementSize requirement
                // applies only to fixed-length buffers; a resizable
                // buffer with auto length is length-tracking and simply
                // floors (bytesAvailable / elementSize).
                if !buf.is_resizable(interp.gc_heap()) && !remaining.is_multiple_of(bpe) {
                    return Err(interp.err_range(
                        (format!("buffer length minus the offset must be a multiple of {bpe}"))
                            .into(),
                    ));
                }
                remaining / bpe
            }
            Some(n) => {
                if n > (buf_len - byte_offset) / bpe {
                    return Err(interp.err_range(("invalid typed array length".to_string()).into()));
                }
                n
            }
        };
        // §23.2.5.1 — an absent length over a resizable or growable
        // buffer makes [[ArrayLength]] AUTO.
        let tracking = requested_length.is_none()
            && (buf.is_resizable(interp.gc_heap()) || buf.is_growable(interp.gc_heap()));
        let view = JsTypedArray::new_with_extent(
            interp.gc_heap_mut(),
            buf,
            kind,
            byte_offset,
            length,
            tracking,
        )
        .map_err(oom_to_vm)?;
        interp.register_typed_array_realm_proto(view);
        return Ok(Value::typed_array(view));
    }
    if let Some(src) = first.as_typed_array(interp.gc_heap()) {
        if src.kind() == kind {
            return typed_array_copy::copy_same_kind(src, interp);
        }
        if src.is_out_of_bounds(interp.gc_heap()) {
            return Err(VmError::TypeMismatch);
        }
        let len = src.length(interp.gc_heap());
        return convert_elements(kind, source, len, interp, |vm, value, i| {
            let view = value
                .as_typed_array(vm.gc_heap())
                .ok_or(VmError::TypeMismatch)?;
            view.get(vm.gc_heap_mut(), i).map_err(oom_to_vm)
        });
    }
    if let Some(arr) = first.as_array() {
        let len = crate::array::len(arr, interp.gc_heap());
        return convert_elements(kind, source, len, interp, |vm, value, i| {
            let array = value.as_array().ok_or(VmError::TypeMismatch)?;
            Ok(crate::array::get(array, vm.gc_heap_mut(), i))
        });
    }
    if first.is_number() || first.is_boolean() || first.is_null() || first.is_string() {
        let length = to_index(&first, interp.gc_heap_mut()).ok_or(VmError::TypeMismatch)? as usize;
        return new_zeroed_typed_array(kind, length, interp);
    }
    if let Some(obj) = first.as_object() {
        let length_value =
            crate::object::get(obj, interp.gc_heap_mut(), "length").unwrap_or(Value::undefined());
        let len =
            to_index(&length_value, interp.gc_heap_mut()).ok_or(VmError::TypeMismatch)? as usize;
        return convert_elements(kind, source, len, interp, |vm, value, i| {
            let object = value.as_object().ok_or(VmError::TypeMismatch)?;
            Ok(crate::object::get(object, vm.gc_heap_mut(), &i.to_string())
                .unwrap_or(Value::undefined()))
        });
    }
    Err(VmError::TypeMismatch)
}

/// Reading another element or coercing a BigInt may move the source and
/// every earlier result. Keep only handles between iterations.
fn convert_elements(
    kind: TypedArrayKind,
    source: crate::Local<'_>,
    len: usize,
    interp: &mut crate::Interpreter,
    mut read: impl FnMut(&mut crate::Interpreter, Value, usize) -> Result<Value, VmError>,
) -> Result<Value, VmError> {
    interp.with_handle_scope(|vm, scope| {
        let mut values = Vec::new();
        values
            .try_reserve_exact(len)
            .map_err(|_| vm.err_range("Invalid typed array length".to_string().into()))?;
        for i in 0..len {
            let source = vm.escape_scoped(source);
            let value = read(vm, source, i)?;
            let converted = coerce_for_kind(vm.gc_heap_mut(), kind, &value)?;
            values.push(vm.scoped_value(scope, converted));
        }
        typed_array_from_handles(kind, &values, vm)
    })
}

/// §6.2.10 SetValueFromBuffer's element-type conversion gates: a
/// BigInt array rejects Number inputs and vice versa per §10.4.5.14.
fn coerce_for_kind(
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

/// Coerce a single TypedArray element write (used by `Op::StoreElement`
/// for indexed access). Raises [`VmError::TypeMismatch`] on
/// kind/value-type mismatch per §10.4.5.14
/// `IntegerIndexedElementSet` step 6.
pub fn coerce_element_for_store(
    gc_heap: &mut otter_gc::GcHeap,
    kind: TypedArrayKind,
    value: &Value,
) -> Result<Value, VmError> {
    coerce_for_kind(gc_heap, kind, value)
}

/// Used by `Array.from` / spread paths — extract the underlying
/// values of a TypedArray as plain `Value`s.
pub fn snapshot_elements(
    t: &JsTypedArray,
    heap: &mut otter_gc::GcHeap,
) -> Result<Vec<Value>, otter_gc::OutOfMemory> {
    let len = t.length(heap);
    let mut out = Vec::with_capacity(len);
    for i in 0..len {
        out.push(t.get(heap, i)?);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NumberValue;
    use otter_bytecode::method_id::{ArrayBufferMethod, SharedArrayBufferMethod};

    #[test]
    fn array_buffer_constructor_with_roots_accounts_backing_store() {
        let mut interp = crate::Interpreter::with_string_heap_cap(1024 * 1024)
            .expect("fixture interpreter bootstrap");
        let args = [Value::number(NumberValue::from_i32(64))];
        let mut external_visit = |_visitor: &mut otter_gc::BodyTracer<'_>| {};

        let before = interp.gc_heap().tracked_bytes();
        let value = array_buffer_call_with_roots(
            ArrayBufferMethod::Construct,
            ValueWindow::from(&args),
            &mut interp,
            &mut external_visit,
        )
        .expect("array buffer");

        assert!(value.is_array_buffer());
        // `tracked_bytes` is heap-allocated payload + external
        // reservations; the GC body adds its own header/payload
        // overhead on top of the 64-byte backing store.
        let after = interp.gc_heap().tracked_bytes();
        assert!(after - before >= 64);
        let _ = value;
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
        let value = interp
            .with_handle_scope(|vm, scope| {
                let length = vm.scoped_value(scope, Value::number_i32(4));
                construct_typed_array(TypedArrayKind::Int16, &[length], vm)
            })
            .expect("typed array");

        assert!(value.is_typed_array());
        let after = interp.gc_heap().tracked_bytes();
        assert!(after - before >= 8);
        let _ = value;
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
        let args = [Value::number(NumberValue::from_i32(64))];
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

        let value = shared_array_buffer_call_with_roots(
            SharedArrayBufferMethod::Construct,
            ValueWindow::from(&args),
            &mut interp,
            &mut external_visit,
        )
        .expect("shared array buffer");

        interp.gc_heap_mut().release_bytes(reserved);
        assert_ne!(pending, before);
        interp.gc_heap().read_payload(pending, |_| ());
        let Some(buffer) = value.as_array_buffer() else {
            panic!("expected array buffer");
        };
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
        let mut options =
            crate::object::alloc_object_old_for_fixture(interp.gc_heap_mut()).expect("options");
        assert!(
            crate::object::define_own_property_in_place(
                &mut options,
                interp.gc_heap_mut(),
                "maxByteLength",
                crate::object::PropertyDescriptor::data(
                    Value::number(NumberValue::from_i32(128)),
                    true,
                    true,
                    true
                )
            )
            .expect("fixture property allocation")
        );
        let args = [
            Value::number(NumberValue::from_i32(64)),
            Value::object(options),
        ];
        let mut external_visit = |_visitor: &mut otter_gc::BodyTracer<'_>| {};

        let before = interp.gc_heap().tracked_bytes();
        let value = shared_array_buffer_call_with_roots(
            SharedArrayBufferMethod::Construct,
            ValueWindow::from(&args),
            &mut interp,
            &mut external_visit,
        )
        .expect("shared array buffer");

        let Some(buffer) = value.as_array_buffer() else {
            panic!("expected array buffer");
        };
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
