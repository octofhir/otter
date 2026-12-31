//! `DataView.prototype.<name>` per ECMA-262 §25.3.4.
//!
//! Each `getX` / `setX` accepts an optional trailing `littleEndian`
//! flag. The default byte order is **big-endian** per §25.3.4.5 step
//! 11. Detached-buffer guard runs on every method per §25.3.1.1 step 5.
//!
//! # Contents
//! [read_view] and [write_view] order coercions, [access] resolves the live range.
//!
//! # Invariants
//! Require the DataView brand before user code and reload the receiver after
//! the last coercion. No buffer handle survives the conversion of a read result.
//!
//! # See also
//! - <https://tc39.es/ecma262/#sec-properties-of-the-dataview-prototype-object>
//! - <https://tc39.es/ecma262/#sec-getviewvalue>
//! - <https://tc39.es/ecma262/#sec-setviewvalue>

use crate::Value;
use crate::ValueWindow;
use crate::bigint::BigIntValue;
use crate::number::NumberValue;
use crate::{NativeCtx, NativeError};

use super::data_view::JsDataView;
use super::{number_value, smi, to_little_endian_flag};

const NAME: &str = "DataView.prototype";

fn bad(reason: &str) -> NativeError {
    NativeError::TypeError {
        name: NAME,
        reason: reason.to_string(),
    }
}

fn range_bad(reason: &str) -> NativeError {
    NativeError::RangeError {
        name: NAME,
        reason: reason.to_string(),
    }
}

fn receiver(ctx: &NativeCtx<'_>) -> Result<JsDataView, NativeError> {
    ctx.this_value()
        .get()
        .as_data_view()
        .ok_or_else(|| bad("receiver is not a DataView"))
}

/// ToIndex and numeric conversions can move, detach or resize the view.
/// A detached or invalid view throws before checking the relative offset.
fn access(
    ctx: &NativeCtx<'_>,
    offset: usize,
    byte_count: usize,
) -> Result<(super::JsArrayBuffer, std::ops::Range<usize>), NativeError> {
    let (buffer, range) = receiver(ctx)?
        .live_range(ctx.heap())
        .ok_or_else(|| bad("DataView is detached or out of bounds"))?;
    if offset + byte_count > range.len() {
        return Err(range_bad("Offset is outside the bounds of the DataView"));
    }
    let start = range.start + offset;
    Ok((buffer, start..start + byte_count))
}

/// §25.3.1.2 step 3 — `SetViewValue` converts the value with `ToBigInt`
/// for the BigInt element types and `ToNumber` otherwise, before the
/// detached-buffer and range checks. The conversion fires its operand's
/// observable coercion and throws (Symbol / cross-numeric-type), with
/// the abrupt completion propagated verbatim.
fn convert_set_value(
    ctx: &mut NativeCtx<'_>,
    is_bigint: bool,
    value: &Value,
) -> Result<Value, NativeError> {
    // A value already of the element's numeric type converts to itself.
    if is_bigint && value.is_big_int() {
        return Ok(*value);
    }
    if let Some(number) = value.as_number().filter(|_| !is_bigint) {
        return Ok(number_value(number.as_f64()));
    }
    let exec = ctx
        .context_ref()
        .ok_or_else(|| bad("missing execution context"))?;
    if is_bigint {
        let big = ctx.with_turn_parts(|interp, stack| {
            crate::coerce::to_big_int_or_throw(interp, stack, exec, value)
                .map_err(|e| e.into_native(interp, NAME))
        })?;
        Ok(Value::big_int(big))
    } else {
        let number = ctx.with_turn_parts(|interp, stack| {
            crate::coerce::to_number_or_throw(interp, stack, exec, value)
                .map_err(|e| e.into_native(interp, NAME))
        })?;
        Ok(number_value(number.as_f64()))
    }
}

fn read_view<F>(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
    byte_count: usize,
    le_arg: usize,
    f: F,
) -> Result<Value, NativeError>
where
    F: FnOnce(&[u8], bool, &mut otter_gc::GcHeap) -> Result<Value, NativeError>,
{
    // §25.3.1.1 GetViewValue order: RequireInternalSlot, ToIndex(index),
    // ToBoolean(littleEndian), detached-buffer guard, range guard.
    receiver(ctx)?;
    let offset = crate::coerce::to_index_or_throw(ctx, args.argument(0), NAME)?;
    let little_endian = to_little_endian_flag(args.get(le_arg).as_ref(), ctx.heap());
    let (buffer, range) = access(ctx, offset, byte_count)?;
    let mut snapshot = [0u8; 8];
    buffer.with_bytes(ctx.heap(), |b| {
        snapshot[..byte_count].copy_from_slice(&b[range]);
    });
    f(&snapshot[..byte_count], little_endian, ctx.heap_mut())
}

fn write_view<F>(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
    byte_count: usize,
    is_bigint: bool,
    f: F,
) -> Result<Value, NativeError>
where
    F: FnOnce(&mut [u8], &Value, bool, &otter_gc::GcHeap),
{
    // §25.3.1.2 SetViewValue order: RequireInternalSlot, ToIndex(index),
    // numeric conversion of the value, ToBoolean(littleEndian),
    // detached-buffer guard, range guard, then the store.
    receiver(ctx)?;
    let offset = crate::coerce::to_index_or_throw(ctx, args.argument(0), NAME)?;
    let raw_value = args.get(1).unwrap_or_default();
    let value = convert_set_value(ctx, is_bigint, &raw_value)?;
    let little_endian = to_little_endian_flag(args.get(2).as_ref(), ctx.heap());
    let (buffer, range) = access(ctx, offset, byte_count)?;
    let mut staging = [0u8; 8];
    let staging = &mut staging[..byte_count];
    f(staging, &value, little_endian, ctx.heap());
    buffer.with_bytes_mut(ctx.heap_mut(), |buf| {
        buf[range].copy_from_slice(staging);
    });
    Ok(Value::undefined())
}

// ---- getX --------------------------------------------------------------

pub(crate) fn dv_get_int8(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    read_view(ctx, args, 1, 1, |s, _, _| {
        Ok(smi(i8::from_le_bytes([s[0]]) as i32))
    })
}

pub(crate) fn dv_get_uint8(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    read_view(ctx, args, 1, 1, |s, _, _| Ok(smi(s[0] as i32)))
}

pub(crate) fn dv_get_int16(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    read_view(ctx, args, 2, 1, |s, le, _| {
        let v = if le {
            i16::from_le_bytes([s[0], s[1]])
        } else {
            i16::from_be_bytes([s[0], s[1]])
        };
        Ok(smi(v as i32))
    })
}

pub(crate) fn dv_get_uint16(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    read_view(ctx, args, 2, 1, |s, le, _| {
        let v = if le {
            u16::from_le_bytes([s[0], s[1]])
        } else {
            u16::from_be_bytes([s[0], s[1]])
        };
        Ok(smi(v as i32))
    })
}

pub(crate) fn dv_get_int32(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    read_view(ctx, args, 4, 1, |s, le, _| {
        let buf = [s[0], s[1], s[2], s[3]];
        let v = if le {
            i32::from_le_bytes(buf)
        } else {
            i32::from_be_bytes(buf)
        };
        Ok(smi(v))
    })
}

pub(crate) fn dv_get_uint32(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    read_view(ctx, args, 4, 1, |s, le, _| {
        let buf = [s[0], s[1], s[2], s[3]];
        let v = if le {
            u32::from_le_bytes(buf)
        } else {
            u32::from_be_bytes(buf)
        };
        Ok(number_value(v as f64))
    })
}

pub(crate) fn dv_get_float32(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    read_view(ctx, args, 4, 1, |s, le, _| {
        let buf = [s[0], s[1], s[2], s[3]];
        let v = if le {
            f32::from_le_bytes(buf)
        } else {
            f32::from_be_bytes(buf)
        };
        Ok(number_value(v as f64))
    })
}

pub(crate) fn dv_get_float64(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    read_view(ctx, args, 8, 1, |s, le, _| {
        let mut buf = [0u8; 8];
        buf.copy_from_slice(s);
        let v = if le {
            f64::from_le_bytes(buf)
        } else {
            f64::from_be_bytes(buf)
        };
        Ok(number_value(v))
    })
}

pub(crate) fn dv_get_float16(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    read_view(ctx, args, 2, 1, |s, le, _| {
        let buf = [s[0], s[1]];
        let bits = if le {
            u16::from_le_bytes(buf)
        } else {
            u16::from_be_bytes(buf)
        };
        Ok(number_value(crate::binary::typed_array::f16_bits_to_f64(
            bits,
        )))
    })
}

pub(crate) fn dv_get_bigint64(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    read_view(ctx, args, 8, 1, |s, le, heap| {
        let mut buf = [0u8; 8];
        buf.copy_from_slice(s);
        let v = if le {
            i64::from_le_bytes(buf)
        } else {
            i64::from_be_bytes(buf)
        };
        let handle = BigIntValue::from_i64(heap, v)?;
        Ok(Value::big_int(handle))
    })
}

pub(crate) fn dv_get_biguint64(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    read_view(ctx, args, 8, 1, |s, le, heap| {
        let mut buf = [0u8; 8];
        buf.copy_from_slice(s);
        let v = if le {
            u64::from_le_bytes(buf)
        } else {
            u64::from_be_bytes(buf)
        };
        let handle = BigIntValue::from_u64(heap, v)?;
        Ok(Value::big_int(handle))
    })
}

// ---- setX --------------------------------------------------------------

fn coerce_number(value: &Value, heap: &otter_gc::GcHeap) -> NumberValue {
    if let Some(n) = value.as_number() {
        return n;
    }
    if let Some(b) = value.as_boolean() {
        return NumberValue::from_i32(if b { 1 } else { 0 });
    }
    if value.is_null() {
        return NumberValue::from_i32(0);
    }
    if value.is_undefined() {
        return NumberValue::from_f64(f64::NAN);
    }
    if let Some(s) = value.as_string(heap) {
        return crate::number::to_number_from_js_string(s, heap);
    }
    NumberValue::from_f64(f64::NAN)
}

/// §7.1.6 `ToInt32`; the 8- and 16-bit setters keep its low bits, since
/// their moduli divide 2^32.
fn coerce_int(value: &Value, heap: &otter_gc::GcHeap) -> i32 {
    crate::number::bitwise::to_int32(coerce_number(value, heap))
}

fn coerce_bigint64(value: &Value, heap: &otter_gc::GcHeap) -> i64 {
    coerce_biguint64(value, heap) as i64
}

fn coerce_biguint64(value: &Value, heap: &otter_gc::GcHeap) -> u64 {
    value.as_big_int().map_or(0, |b| b.to_u64_wrapping(heap))
}

pub(crate) fn dv_set_int8(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    write_view(ctx, args, 1, false, |b, v, _, heap| {
        b[0] = coerce_int(v, heap) as i8 as u8;
    })
}

pub(crate) fn dv_set_uint8(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    write_view(ctx, args, 1, false, |b, v, _, heap| {
        b[0] = coerce_int(v, heap) as u8;
    })
}

pub(crate) fn dv_set_int16(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    write_view(ctx, args, 2, false, |b, v, le, heap| {
        let n = coerce_int(v, heap) as i16;
        let bytes = if le { n.to_le_bytes() } else { n.to_be_bytes() };
        b.copy_from_slice(&bytes);
    })
}

pub(crate) fn dv_set_uint16(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    write_view(ctx, args, 2, false, |b, v, le, heap| {
        let n = coerce_int(v, heap) as u16;
        let bytes = if le { n.to_le_bytes() } else { n.to_be_bytes() };
        b.copy_from_slice(&bytes);
    })
}

pub(crate) fn dv_set_int32(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    write_view(ctx, args, 4, false, |b, v, le, heap| {
        let n = crate::number::bitwise::to_int32(coerce_number(v, heap));
        let bytes = if le { n.to_le_bytes() } else { n.to_be_bytes() };
        b.copy_from_slice(&bytes);
    })
}

pub(crate) fn dv_set_uint32(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    write_view(ctx, args, 4, false, |b, v, le, heap| {
        let n = crate::number::bitwise::to_uint32(coerce_number(v, heap));
        let bytes = if le { n.to_le_bytes() } else { n.to_be_bytes() };
        b.copy_from_slice(&bytes);
    })
}

pub(crate) fn dv_set_float32(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    write_view(ctx, args, 4, false, |b, v, le, heap| {
        let n = coerce_number(v, heap).as_f64() as f32;
        let bytes = if le { n.to_le_bytes() } else { n.to_be_bytes() };
        b.copy_from_slice(&bytes);
    })
}

pub(crate) fn dv_set_float64(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    write_view(ctx, args, 8, false, |b, v, le, heap| {
        let n = coerce_number(v, heap).as_f64();
        let bytes = if le { n.to_le_bytes() } else { n.to_be_bytes() };
        b.copy_from_slice(&bytes);
    })
}

pub(crate) fn dv_set_float16(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    write_view(ctx, args, 2, false, |b, v, le, heap| {
        let n = coerce_number(v, heap).as_f64();
        let bits = crate::binary::typed_array::f64_to_f16_bits(n);
        let bytes = if le {
            bits.to_le_bytes()
        } else {
            bits.to_be_bytes()
        };
        b.copy_from_slice(&bytes);
    })
}

pub(crate) fn dv_set_bigint64(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    write_view(ctx, args, 8, true, |b, v, le, heap| {
        let n = coerce_bigint64(v, heap);
        let bytes = if le { n.to_le_bytes() } else { n.to_be_bytes() };
        b.copy_from_slice(&bytes);
    })
}

pub(crate) fn dv_set_biguint64(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    write_view(ctx, args, 8, true, |b, v, le, heap| {
        let n = coerce_biguint64(v, heap);
        let bytes = if le { n.to_le_bytes() } else { n.to_be_bytes() };
        b.copy_from_slice(&bytes);
    })
}

/// `DataView.prototype` getter access for `buffer`, `byteLength`,
/// `byteOffset`, routed through `Op::LoadProperty`.
#[must_use]
pub fn load_property(view: &JsDataView, heap: &otter_gc::GcHeap, name: &str) -> Value {
    let buffer = view.buffer(heap);
    if buffer.is_detached(heap) {
        return match name {
            "buffer" => Value::array_buffer(buffer),
            _ => smi(0),
        };
    }
    match name {
        "buffer" => Value::array_buffer(buffer),
        "byteLength" => smi(view.byte_length(heap) as i32),
        "byteOffset" => smi(view.byte_offset(heap) as i32),
        _ => Value::undefined(),
    }
}
