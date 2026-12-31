//! Binary-data values: `ArrayBuffer`, `DataView`, and `TypedArray` constructors.
//!
//! # Contents
//! - [`array_buffer`] — `JsArrayBuffer` value type.
//! - [`data_view`] — `JsDataView` value type.
//! - [`typed_array`] — `JsTypedArray` value type and
//!   [`typed_array::TypedArrayKind`] enum.
//! - [`dispatch`] allocates typed views from prepared lengths, ranges and elements.
//! - [`array_buffer_prototype`] / [`data_view_prototype`] /
//!   [`typed_array_prototype`] — prototype native method helpers.
//! - `typed_array_fill` — shared scalar encoding and guarded fill byte batches.
//!
//! # Invariants
//! - Array and TypedArray fill keep their distinct coercion/validation protocols.
//! - Shared fill stores admit only matching primitives in fixed local buffers;
//!   no buffer borrow crosses a native work checkpoint.
//!
//! # See also
//! - <https://tc39.es/ecma262/#sec-arraybuffer-objects>
//! - <https://tc39.es/ecma262/#sec-typedarray-objects>
//! - <https://tc39.es/ecma262/#sec-dataview-objects>

pub mod array_buffer;
pub mod array_buffer_prototype;
pub mod byte_storage;
pub mod data_view;
pub mod data_view_prototype;
pub mod dispatch;
pub mod typed_array;
mod typed_array_fill;
pub mod typed_array_prototype;

pub use array_buffer::{
    BufferStorage, JsArrayBuffer, LOCAL_ARRAY_BUFFER_BODY_TYPE_TAG, LocalArrayBufferBodyGc,
    LocalArrayBufferHandle, SHARED_ARRAY_BUFFER_BODY_TYPE_TAG, SharedArrayBufferBodyGc,
    SharedArrayBufferHandle, alloc_local_array_buffer, alloc_shared_array_buffer,
};
pub use data_view::{
    DATA_VIEW_BODY_TYPE_TAG, DataViewBodyGc, DataViewHandle, JsDataView, alloc_data_view,
};
pub use typed_array::{
    JsTypedArray, TYPED_ARRAY_BODY_TYPE_TAG, TypedArrayBodyGc, TypedArrayHandle, TypedArrayKind,
};

use crate::Value;

/// §7.1.4 `ToNumber` for the `littleEndian` flag — a missing or
/// `undefined` argument falls back to `false` (big-endian, the spec
/// default). Truthiness on the value follows §7.1.2 `ToBoolean`.
#[must_use]
pub fn to_little_endian_flag(value: Option<&Value>, heap: &otter_gc::GcHeap) -> bool {
    match value {
        None => false,
        Some(v) if v.is_undefined() => false,
        Some(v) => v.to_boolean(heap),
    }
}

/// Construct a `Value::Number` from an `f64`.
#[must_use]
pub fn number_value(n: f64) -> Value {
    Value::number_f64(n)
}

/// Construct a `Value::Number` from a small integer.
#[must_use]
pub fn smi(n: i32) -> Value {
    Value::number_i32(n)
}

/// Spec-canonical `[Symbol.toStringTag]` rendering for binary
/// values. Used by the `Object.prototype.toString` intercept and
/// by display formatting.
///
/// # See also
/// - <https://tc39.es/ecma262/#sec-get-arraybuffer.prototype-%40%40tostringtag>
/// - <https://tc39.es/ecma262/#sec-get-%25typedarray%25.prototype-%40%40tostringtag>
/// - <https://tc39.es/ecma262/#sec-get-dataview.prototype-%40%40tostringtag>
#[must_use]
pub fn to_string_tag_for(value: &Value, heap: &otter_gc::GcHeap) -> Option<&'static str> {
    if value.is_array_buffer() {
        return Some("ArrayBuffer");
    }
    if value.is_data_view() {
        return Some("DataView");
    }
    if let Some(t) = value.as_typed_array(heap) {
        return Some(t.kind().name());
    }
    None
}
