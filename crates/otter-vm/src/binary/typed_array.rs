//! `TypedArray` value (ECMA-262 §23.2) and its element-kind enum.
//!
//! A `TypedArray` is a typed view over an [`super::JsArrayBuffer`].
//! The view records its element kind, byte offset into the buffer,
//! and length in elements; reads / writes coerce through the
//! kind-specific element-type rules per §6.2.10
//! `GetValueFromBuffer` / `SetValueFromBuffer`.
//!
//! All multi-byte integer / float access is little-endian on disk —
//! matching the §6.2.10 platform-default for `TypedArray` views per
//! §6.2.10.1 `IsBigEndian` (always `false`).
//!
//! # Contents
//! - [`TypedArrayKind`] — element-type tag with read / write helpers.
//! - [`JsTypedArray`] — cheap-to-clone view handle.
//! - [`TypedArrayBodyGc`] — internal storage.
//! - [`IndexedView`] selects geometry and kind in one body read.
//! - [`IndexedView`] validates the live extent within each buffer access.
//!   Shared storage takes a fresh locked extent for every indexed access.
//!
//! # Invariants
//! - The first body word identifies both the cell family and its immutable
//!   element kind. A moving collection preserves that word.
//! - An indexed access validates the whole fixed view or the current AUTO
//!   extent against the very bytes it accesses, including while a shared
//!   buffer is locked. Fixed-width chunks skip any partial trailing element.
//! - The data cache and geometry are set during construction. A non-null
//!   cache requires a complete view in a fixed local buffer. Detaching leaves its
//!   cached address guarded by the isolate's detach protector.
//!   Images retain the buffer handle and omit the cached data address.
//!
//! # See also
//! - <https://tc39.es/ecma262/#sec-typedarray-objects>
//! - <https://tc39.es/ecma262/#sec-getvaluefrombuffer>
//! - <https://tc39.es/ecma262/#sec-setvaluefrombuffer>

#![forbid(unsafe_code)]

use crate::Value;
use crate::bigint::BigIntValue;
use crate::heap_read::CurrentMutation as _;
use crate::heap_read::CurrentPayload as _;
use crate::number::{NumberValue, bitwise};

use super::array_buffer::JsArrayBuffer;

/// One of the concrete TypedArray element kinds.
///
/// The VM owns element identities and their storage widths.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u32)]
pub enum TypedArrayKind {
    /// `Int8Array` — signed 1-byte integer.
    Int8 = 0,
    /// `Uint8Array` — unsigned 1-byte integer.
    Uint8 = 1,
    /// `Uint8ClampedArray` — unsigned 1-byte, clamped on store
    /// per §6.1.6 `ToUint8Clamp`.
    Uint8Clamped = 2,
    /// `Int16Array` — signed 2-byte integer.
    Int16 = 3,
    /// `Uint16Array` — unsigned 2-byte integer.
    Uint16 = 4,
    /// `Int32Array` — signed 4-byte integer.
    Int32 = 5,
    /// `Uint32Array` — unsigned 4-byte integer.
    Uint32 = 6,
    /// `Float32Array` — IEEE-754 single.
    Float32 = 7,
    /// `Float64Array` — IEEE-754 double.
    Float64 = 8,
    /// `BigInt64Array` — signed 8-byte integer; values are JS
    /// `BigInt`.
    BigInt64 = 9,
    /// `BigUint64Array` — unsigned 8-byte integer; values are JS
    /// `BigInt`.
    BigUint64 = 10,
    /// `Float16Array` — IEEE-754 half (binary16).
    Float16 = 11,
}

impl TypedArrayKind {
    const COUNT: u8 = Self::Float16 as u8 + 1;

    /// The immutable cell map, identifying the typed view and element kind.
    #[must_use]
    pub const fn cell_map(self) -> otter_gc::cell_map::CellMap {
        otter_gc::cell_map::CellMap::of_variant(TYPED_ARRAY_BODY_TYPE_TAG, self as u8)
    }

    /// Parse a constructor name into a kind. Returns `None` for any
    /// other name; the dispatcher uses that to fall through.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "Int8Array" => Self::Int8,
            "Uint8Array" => Self::Uint8,
            "Uint8ClampedArray" => Self::Uint8Clamped,
            "Int16Array" => Self::Int16,
            "Uint16Array" => Self::Uint16,
            "Int32Array" => Self::Int32,
            "Uint32Array" => Self::Uint32,
            "Float32Array" => Self::Float32,
            "Float64Array" => Self::Float64,
            "BigInt64Array" => Self::BigInt64,
            "BigUint64Array" => Self::BigUint64,
            "Float16Array" => Self::Float16,
            _ => return None,
        })
    }

    /// Decode a discriminant produced by [`as_u32`](Self::as_u32).
    #[must_use]
    pub fn from_u32(value: u32) -> Option<Self> {
        Some(match value {
            0 => Self::Int8,
            1 => Self::Uint8,
            2 => Self::Uint8Clamped,
            3 => Self::Int16,
            4 => Self::Uint16,
            5 => Self::Int32,
            6 => Self::Uint32,
            7 => Self::Float32,
            8 => Self::Float64,
            9 => Self::BigInt64,
            10 => Self::BigUint64,
            11 => Self::Float16,
            _ => return None,
        })
    }

    /// Encode as the `u32` carried by `Operand::ConstIndex`.
    #[must_use]
    #[inline]
    pub fn as_u32(self) -> u32 {
        self as u32
    }

    /// Constructor name for diagnostics and `[Symbol.toStringTag]`.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Int8 => "Int8Array",
            Self::Uint8 => "Uint8Array",
            Self::Uint8Clamped => "Uint8ClampedArray",
            Self::Int16 => "Int16Array",
            Self::Uint16 => "Uint16Array",
            Self::Int32 => "Int32Array",
            Self::Uint32 => "Uint32Array",
            Self::Float32 => "Float32Array",
            Self::Float64 => "Float64Array",
            Self::BigInt64 => "BigInt64Array",
            Self::BigUint64 => "BigUint64Array",
            Self::Float16 => "Float16Array",
        }
    }

    /// Bytes per element per §6.2.10 Table 71.
    #[must_use]
    pub const fn bytes_per_element(self) -> usize {
        match self {
            Self::Int8 | Self::Uint8 | Self::Uint8Clamped => 1,
            Self::Int16 | Self::Uint16 | Self::Float16 => 2,
            Self::Int32 | Self::Uint32 | Self::Float32 => 4,
            Self::Float64 | Self::BigInt64 | Self::BigUint64 => 8,
        }
    }

    /// `true` when the element-type is BigInt (`BigInt64Array` /
    /// `BigUint64Array`).
    #[must_use]
    pub const fn is_bigint(self) -> bool {
        matches!(self, Self::BigInt64 | Self::BigUint64)
    }

    /// Decode the low element-width bits as a JavaScript value. BigInt
    /// allocates its boxed result after the backing-buffer borrow has ended.
    #[inline]
    pub(crate) fn decode_bits(
        self,
        heap: &mut otter_gc::GcHeap,
        bits: u64,
    ) -> Result<Value, otter_gc::OutOfMemory> {
        Ok(match self {
            Self::BigInt64 => Value::big_int(BigIntValue::from_i64(heap, bits as i64)?),
            Self::BigUint64 => Value::big_int(BigIntValue::from_u64(heap, bits)?),
            _ => Value::number(self.decode_number(bits).expect("numeric element kind")),
        })
    }

    /// Read a Number directly from element bits under a shared heap borrow.
    /// BigInt kinds return None without allocating a boxed value.
    #[inline]
    pub(crate) fn decode_number(self, bits: u64) -> Option<NumberValue> {
        Some(match self {
            Self::Int8 => NumberValue::Smi(bits as i8 as i32),
            Self::Uint8 | Self::Uint8Clamped => NumberValue::Smi(bits as u8 as i32),
            Self::Int16 => NumberValue::Smi(bits as i16 as i32),
            Self::Uint16 => NumberValue::Smi(bits as u16 as i32),
            Self::Int32 => NumberValue::Smi(bits as i32),
            Self::Uint32 => NumberValue::Double(bits as u32 as f64),
            Self::Float16 => NumberValue::Double(f16_bits_to_f64(bits as u16)),
            Self::Float32 => NumberValue::Double(f32::from_bits(bits as u32) as f64),
            Self::Float64 => NumberValue::Double(f64::from_bits(bits)),
            Self::BigInt64 | Self::BigUint64 => return None,
        })
    }

    /// Encode an element in its low bits, zero-extending narrow kinds.
    #[inline]
    pub(crate) fn encode_bits(self, heap: &otter_gc::GcHeap, value: &Value) -> u64 {
        match self {
            Self::Int8 | Self::Uint8 => number_to_int32(value, heap) as u8 as u64,
            Self::Uint8Clamped => u64::from(to_uint8_clamp(value, heap)),
            Self::Int16 | Self::Uint16 => number_to_int32(value, heap) as u16 as u64,
            Self::Int32 | Self::Uint32 => {
                u64::from(bitwise::to_uint32(value_to_number(value, heap)))
            }
            Self::Float16 => u64::from(f64_to_f16_bits(value_to_number(value, heap).as_f64())),
            Self::Float32 => u64::from((value_to_number(value, heap).as_f64() as f32).to_bits()),
            Self::Float64 => value_to_number(value, heap).as_f64().to_bits(),
            Self::BigInt64 => value_to_bigint64(value, heap) as u64,
            Self::BigUint64 => value_to_biguint64(value, heap),
        }
    }
}

/// Decode IEEE-754 binary16 bits into an `f64`.
#[must_use]
pub fn f16_bits_to_f64(bits: u16) -> f64 {
    let sign = if (bits >> 15) & 1 == 1 { -1.0 } else { 1.0 };
    let exp = ((bits >> 10) & 0x1f) as i32;
    let mant = (bits & 0x3ff) as f64;
    let magnitude = if exp == 0 {
        // Subnormal (or zero): value = mantissa × 2^-24.
        mant * 2f64.powi(-24)
    } else if exp == 0x1f {
        if mant == 0.0 { f64::INFINITY } else { f64::NAN }
    } else {
        // Normal: (1 + mantissa/1024) × 2^(exp-15).
        (1.0 + mant / 1024.0) * 2f64.powi(exp - 15)
    };
    sign * magnitude
}

/// Round an `f64` to IEEE-754 binary16, returning the half's bit
/// pattern. Round-to-nearest, ties-to-even; overflow saturates to
/// ±Infinity, NaN maps to a canonical quiet NaN.
#[must_use]
pub fn f64_to_f16_bits(value: f64) -> u16 {
    if value.is_nan() {
        return 0x7E00;
    }
    let sign: u16 = if value.is_sign_negative() {
        0x8000
    } else {
        0x0000
    };
    let a = value.abs();
    if a.is_infinite() {
        return sign | 0x7C00;
    }
    if a == 0.0 {
        return sign;
    }
    // 65520 is the midpoint between the largest finite half (65504)
    // and 2^16; ties-to-even rounds it (and anything larger) to ∞.
    if a >= 65520.0 {
        return sign | 0x7C00;
    }
    let bits = a.to_bits();
    let exp = ((bits >> 52) & 0x7ff) as i32 - 1023;
    let mant = bits & 0x000F_FFFF_FFFF_FFFF;
    let sig = (1u64 << 52) | mant; // 53-bit significand; a = sig × 2^(exp-52)
    // Drop `shift` low bits of `sig` to land on the half's ULP:
    // normal ULP exponent is exp-10 (shift 42), subnormal is fixed at
    // 2^-24 (shift 28-exp).
    let (shift, subnormal) = if exp < -14 {
        (28 - exp, true)
    } else {
        (42, false)
    };
    if shift >= 64 {
        return sign; // far below the smallest subnormal → 0
    }
    let shift = shift as u32;
    let mut q = sig >> shift;
    if shift > 0 {
        let rem = sig & ((1u64 << shift) - 1);
        let half = 1u64 << (shift - 1);
        if rem > half || (rem == half && (q & 1) == 1) {
            q += 1;
        }
    }
    if subnormal {
        // q ∈ [0, 1024]; the raw bits encode the subnormal directly,
        // and q == 1024 carries into the smallest normal (exp field 1).
        sign | (q as u16)
    } else if q >= 2048 {
        // Mantissa carry bumped the exponent.
        let new_exp = exp + 1;
        if new_exp > 15 {
            return sign | 0x7C00;
        }
        sign | (((new_exp + 15) as u16) << 10)
    } else {
        let biased = (exp + 15) as u16;
        sign | (biased << 10) | ((q as u16) & 0x3FF)
    }
}

/// §7.1.6 `ToInt32(value)`. The 8- and 16-bit conversions (§7.1.8–§7.1.11)
/// keep its low bits: their moduli divide 2^32.
fn number_to_int32(value: &Value, heap: &otter_gc::GcHeap) -> i32 {
    bitwise::to_int32(value_to_number(value, heap))
}

/// §6.1.6.1 `ToUint8Clamp(value)`.
fn to_uint8_clamp(value: &Value, heap: &otter_gc::GcHeap) -> u8 {
    let n = value_to_number(value, heap).as_f64();
    if n.is_nan() || n <= 0.0 {
        return 0;
    }
    if n >= 255.0 {
        return 255;
    }
    // Round to even on .5 ties per §6.1.6.1.5 step 8.
    let floor = n.floor();
    let frac = n - floor;
    if frac < 0.5 {
        return floor as u8;
    }
    if frac > 0.5 {
        return (floor + 1.0) as u8;
    }
    let f = floor as u64;
    if f.is_multiple_of(2) {
        floor as u8
    } else {
        (floor + 1.0) as u8
    }
}

/// Coerce a JS value to a Number per §7.1.4 ToNumber. BigInt → drop
/// to NaN (the per-kind path handles BigInt arrays separately).
fn value_to_number(value: &Value, heap: &otter_gc::GcHeap) -> NumberValue {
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

/// §6.1.6.2.4 `BigInt::toInt64` — wrap to signed 64-bit. Non-BigInt
/// values fall through `ToBigInt` (here approximated by 0 for
/// non-coercible inputs; the dispatcher rejects bad types upstream).
fn value_to_bigint64(value: &Value, heap: &otter_gc::GcHeap) -> i64 {
    value_to_biguint64(value, heap) as i64
}

/// §6.1.6.2.5 `BigInt::toUint64`.
fn value_to_biguint64(value: &Value, heap: &otter_gc::GcHeap) -> u64 {
    if let Some(b) = value.as_big_int() {
        b.to_u64_wrapping(heap)
    } else {
        value.as_boolean().map_or(0, u64::from)
    }
}

/// Reserved [`otter_gc::SafeTraceable::TYPE_TAG`] for [`TypedArrayBodyGc`].
pub const TYPED_ARRAY_BODY_TYPE_TAG: u8 = 0x2b;

/// GC body for `Value::TypedArray` per ECMA-262 §23.2.
///
/// Mutations publish the lookup start together with the corresponding
/// prototype or expando under the same insertion barrier.
///
/// `#[repr(C)]` so generated code can read the kind in the map word,
/// `byte_offset`, `length`, and the embedded `buffer` handle for inline
/// element access. Field order is load-bearing; the offset
/// constants below are `offset_of!`-derived so they stay correct if it
/// changes, and the JIT bakes them at compile time.
#[derive(Debug)]
#[repr(C)]
pub struct TypedArrayBodyGc {
    /// Map word at body offset 0, with the immutable element kind.
    map: otter_gc::cell_map::CellMap,
    /// Backing buffer.
    buffer: JsArrayBuffer,
    /// §23.2.5.1 — `true` when constructed over a resizable buffer
    /// without an explicit length: [[ArrayLength]] is AUTO and tracks
    /// the buffer's current byte length.
    length_tracking: bool,
    /// Byte offset into the backing buffer at construction time.
    byte_offset: usize,
    /// Element count at construction time.
    length: usize,
    /// Lazy expando bag for non-canonical-numeric own properties; the null
    /// handle until the first one is created, so generated code proves its
    /// absence by reading one zero word.
    pub expando: crate::object::JsObject,
    /// The ordinary object every named lookup on this view starts at, once
    /// proven: no expando bag, and the view's [[Prototype]] is this object.
    /// The null handle leaves the lookup to the runtime.
    pub lookup_start: crate::object::JsObject,
    /// §10.1.2 [[SetPrototypeOf]] override. A hole selects the
    /// per-kind `%TypedArray%.prototype` chain. Null is an override.
    custom_proto: Value,
    /// Cached element base (`buffer data + byte_offset`) for a view over a
    /// fixed-length local buffer, null otherwise. Such storage never moves,
    /// so the base stays valid until a detach, which first trips the
    /// isolate's detach protector; generated access trusts it only while
    /// that protector is intact.
    data: *mut u8,
}

/// Byte offset of [`TypedArrayBodyGc::data`] from the body start.
pub const TYPED_ARRAY_BODY_DATA_OFFSET: usize = std::mem::offset_of!(TypedArrayBodyGc, data);

impl otter_gc::trace::SeverRestoredPayload for TypedArrayBodyGc {
    /// Clear the source isolate's cached address before the first restored
    /// access so the view reads through its buffer.
    fn sever_restored_payload(mut body: otter_gc::trace::Restoring<'_, Self>) {
        body.write(otter_gc::gc_field!(Self, data), std::ptr::null_mut());
    }
}

/// Byte offset of [`TypedArrayBodyGc::buffer`] from the body start
/// (i.e. from the GC payload base, *after* the header). The baseline
/// JIT reads the embedded [`JsArrayBuffer`] storage discriminant +
/// handle through this when inlining element access.
pub const TYPED_ARRAY_BODY_BUFFER_OFFSET: usize = std::mem::offset_of!(TypedArrayBodyGc, buffer);
/// Byte offset of [`TypedArrayBodyGc::byte_offset`] from the body
/// start. Added to the buffer data pointer when the JIT addresses an
/// element.
pub const TYPED_ARRAY_BODY_BYTE_OFFSET_OFFSET: usize =
    std::mem::offset_of!(TypedArrayBodyGc, byte_offset);
/// Byte offset of [`TypedArrayBodyGc::length`] (element count) from the
/// body start. The JIT bounds-checks the index against this.
pub const TYPED_ARRAY_BODY_LENGTH_OFFSET: usize = std::mem::offset_of!(TypedArrayBodyGc, length);
/// Byte offset of [`TypedArrayBodyGc::expando`] from the body start: a
/// 4-byte compressed handle that reads zero exactly while the view owns no
/// named property.
pub const TYPED_ARRAY_BODY_EXPANDO_OFFSET: usize = std::mem::offset_of!(TypedArrayBodyGc, expando);
/// Byte offset of [`TypedArrayBodyGc::lookup_start`] from the body start: a
/// 4-byte compressed handle, zero while no lookup start is proven.
pub const TYPED_ARRAY_BODY_LOOKUP_START_OFFSET: usize =
    std::mem::offset_of!(TypedArrayBodyGc, lookup_start);
/// Byte offset of [`TypedArrayBodyGc::length_tracking`] from the body
/// start. The JIT bails inline access when this flag is set (the cached
/// `length` is then stale and the live byte length must be recomputed).
pub const TYPED_ARRAY_BODY_LENGTH_TRACKING_OFFSET: usize =
    std::mem::offset_of!(TypedArrayBodyGc, length_tracking);

const _: () = assert!(std::mem::offset_of!(TypedArrayBodyGc, map) == 0);
const _: () = assert!(size_of::<TypedArrayBodyGc>() <= 56);

impl otter_gc::SafeTraceable for TypedArrayBodyGc {
    otter_gc::image_scalars!(
        map,
        buffer,
        length_tracking,
        byte_offset,
        length,
        expando,
        lookup_start,
        custom_proto;
        skip data;
        |_body, _tail| {}
    );
    const TYPE_TAG: u8 = TYPED_ARRAY_BODY_TYPE_TAG;
    const MAP: otter_gc::cell_map::MapLayout<Self> = otter_gc::cell_map::MapLayout::new(
        otter_gc::cell_map::MapWord::Variants {
            tag: TYPED_ARRAY_BODY_TYPE_TAG,
            count: TypedArrayKind::COUNT,
        },
        std::mem::offset_of!(Self, map),
        |body: &Self| body.map.word(),
    );

    fn trace_slots_safe(&mut self, visitor: &mut otter_gc::BodyTracer<'_>) {
        // Forward to the buffer's GC handle so the backing ArrayBuffer
        // body survives the cycle.
        self.buffer.trace_handle(visitor);
        if !self.expando.is_null() {
            visitor.handle(&mut self.expando);
        }
        self.custom_proto.trace_body(visitor);
        if !self.lookup_start.is_null() {
            visitor.handle(&mut self.lookup_start);
        }
    }
}

impl TypedArrayBodyGc {
    fn kind(&self) -> TypedArrayKind {
        TypedArrayKind::from_u32(self.map.variant()).expect("initialized typed array kind")
    }

    pub(crate) fn visit_function_ids(&self, visitor: &mut dyn FnMut(u32)) {
        crate::code_liveness::visit_value(&self.custom_proto, visitor);
    }
}

/// 4-byte compressed GC handle to a [`TypedArrayBodyGc`]. `Copy`.
/// Packs into [`crate::Value`] under `TAG_PTR_OBJECT`.
pub type TypedArrayHandle = otter_gc::Gc<TypedArrayBodyGc>;

/// Cheap-to-copy TypedArray view.
///
/// Backed by a 4-byte compressed GC handle; `Copy + Eq + Hash`.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash)]
pub struct JsTypedArray {
    handle: TypedArrayHandle,
    /// Element kind is fixed at construction; cached here so hot
    /// paths (`kind()`, `bytes_per_element`) stay heap-free.
    cached_kind: TypedArrayKind,
}

impl otter_gc::trace::ImageScalar for TypedArrayKind {
    fn write_image_scalar(&self, dst: &mut [u8]) {
        (*self as u32).write_image_scalar(dst);
    }
}

otter_gc::image_record!(JsTypedArray, handle, cached_kind);

#[derive(Clone, Copy)]
struct ViewExtent {
    offset: usize,
    length: usize,
    tracking: bool,
}

impl ViewExtent {
    #[inline]
    fn length_in(self, bytes: usize, width: usize) -> Option<usize> {
        let available = bytes.checked_sub(self.offset)? / width;
        if self.tracking {
            Some(available)
        } else {
            (self.length <= available).then_some(self.length)
        }
    }

    /// Expose only complete elements. A truncated fixed view loses even
    /// its first element, whereas a tracking view retains the live prefix.
    #[inline]
    fn restrict(self, bytes: &[u8], width: usize) -> &[u8] {
        let Some(len) = self.length_in(bytes.len(), width) else {
            return &[];
        };
        &bytes[self.offset..][..len * width]
    }

    #[inline]
    fn write<const N: usize>(self, bytes: &mut [u8], index: usize, bits: [u8; N]) -> bool {
        let Some(tail) = bytes.get_mut(self.offset..) else {
            return false;
        };
        let (elements, _) = tail.as_chunks_mut::<N>();
        let view = if self.tracking {
            elements
        } else if let Some(fixed) = elements.get_mut(..self.length) {
            fixed
        } else {
            return false;
        };
        let Some(slot) = view.get_mut(index) else {
            return false;
        };
        *slot = bits;
        true
    }
}

/// One direct element operation. This view contains a movable buffer edge,
/// so consume it before any allocation or JavaScript entry.
#[derive(Clone, Copy)]
pub(crate) struct IndexedView {
    pub(crate) kind: TypedArrayKind,
    buffer: JsArrayBuffer,
    extent: ViewExtent,
}

impl TypedArrayBodyGc {
    #[inline]
    fn indexed(&self, kind: TypedArrayKind) -> IndexedView {
        IndexedView {
            kind,
            buffer: self.buffer,
            extent: ViewExtent {
                offset: self.byte_offset,
                length: self.length,
                tracking: self.length_tracking,
            },
        }
    }

    #[inline]
    pub(crate) fn indexed_view(&self) -> IndexedView {
        self.indexed(self.kind())
    }
}

#[inline]
fn read_bits(kind: TypedArrayKind, bytes: &[u8], index: usize) -> Option<u64> {
    match kind.bytes_per_element() {
        1 => Some(u64::from(*bytes.get(index)?)),
        2 => Some(u64::from(u16::from_le_bytes(
            *bytes.as_chunks().0.get(index)?,
        ))),
        4 => Some(u64::from(u32::from_le_bytes(
            *bytes.as_chunks().0.get(index)?,
        ))),
        8 => Some(u64::from_le_bytes(*bytes.as_chunks().0.get(index)?)),
        _ => unreachable!("invalid element width"),
    }
}

impl IndexedView {
    #[inline]
    pub(crate) fn length(self, heap: &otter_gc::GcHeap) -> usize {
        self.extent
            .length_in(self.buffer.byte_length(heap), self.kind.bytes_per_element())
            .unwrap_or(0)
    }

    pub(crate) fn read(self, heap: &otter_gc::GcHeap, index: usize) -> Option<u64> {
        let width = self.kind.bytes_per_element();
        self.buffer.with_bytes(heap, |bytes| {
            read_bits(self.kind, self.extent.restrict(bytes, width), index)
        })
    }

    /// Report whether the same locked access that tested the extent wrote a slot.
    pub(crate) fn write(self, heap: &mut otter_gc::GcHeap, index: usize, bits: u64) -> bool {
        let width = self.kind.bytes_per_element();
        let Self { buffer, extent, .. } = self;
        buffer.with_bytes_mut(heap, |bytes| match width {
            1 => extent.write(bytes, index, [bits as u8]),
            2 => extent.write(bytes, index, (bits as u16).to_le_bytes()),
            4 => extent.write(bytes, index, (bits as u32).to_le_bytes()),
            8 => extent.write(bytes, index, bits.to_le_bytes()),
            _ => unreachable!("invalid element width"),
        })
    }
}

impl JsTypedArray {
    /// Build a view at `byte_offset` over `length` elements of `kind`.
    /// Caller must already have validated alignment and bounds.
    ///
    /// # Errors
    ///
    /// Surfaces [`otter_gc::OutOfMemory`] verbatim.
    pub fn new(
        heap: &mut otter_gc::GcHeap,
        buffer: JsArrayBuffer,
        kind: TypedArrayKind,
        byte_offset: usize,
        length: usize,
    ) -> Result<Self, otter_gc::OutOfMemory> {
        Self::new_with_extent(heap, buffer, kind, byte_offset, length, false)
    }

    /// Construct the final extent and cache before publishing the view.
    pub(crate) fn new_with_extent(
        heap: &mut otter_gc::GcHeap,
        buffer: JsArrayBuffer,
        kind: TypedArrayKind,
        byte_offset: usize,
        length: usize,
        length_tracking: bool,
    ) -> Result<Self, otter_gc::OutOfMemory> {
        let data = if length_tracking {
            std::ptr::null_mut()
        } else {
            buffer
                .fixed_view_data(heap, byte_offset, length, kind.bytes_per_element())
                .unwrap_or(std::ptr::null_mut())
        };
        let handle = heap.alloc(TypedArrayBodyGc {
            map: kind.cell_map(),
            buffer,
            byte_offset,
            length,
            length_tracking,
            expando: crate::object::JsObject::null(),
            custom_proto: Value::hole(),
            lookup_start: crate::object::JsObject::null(),
            data,
        })?;
        Ok(Self {
            handle,
            cached_kind: kind,
        })
    }

    /// Rewrap an existing handle. Caller must have read the kind out
    /// of the body separately (or know it by construction).
    #[must_use]
    pub fn from_handle(handle: TypedArrayHandle, kind: TypedArrayKind) -> Self {
        Self {
            handle,
            cached_kind: kind,
        }
    }

    /// Rewrap an existing handle by reading the element kind out of
    /// the body once. Used by `Value::as_typed_array` and call sites
    /// that recover the wrapper from a tagged `Value`.
    #[must_use]
    pub fn from_handle_with_heap(heap: &otter_gc::GcHeap, handle: TypedArrayHandle) -> Self {
        let cached_kind = heap.read_payload(handle, TypedArrayBodyGc::kind);
        Self {
            handle,
            cached_kind,
        }
    }

    /// Underlying GC handle.
    #[must_use]
    pub fn handle(self) -> TypedArrayHandle {
        self.handle
    }

    /// Read the lazy expando bag, if one has been created.
    #[must_use]
    pub fn expando(self, heap: &otter_gc::GcHeap) -> Option<crate::object::JsObject> {
        heap.read_payload(self.handle, |body| {
            (!body.expando.is_null()).then_some(body.expando)
        })
    }

    /// §10.1.2 — custom [[Prototype]] override, if one was set.
    #[must_use]
    pub fn custom_proto(self, heap: &otter_gc::GcHeap) -> Option<crate::Value> {
        heap.read_payload(self.handle, |body| {
            (!body.custom_proto.is_hole()).then_some(body.custom_proto)
        })
    }

    /// Install a [[SetPrototypeOf]] override (object / proxy / null).
    pub fn set_custom_proto(self, heap: &mut otter_gc::GcHeap, proto: crate::Value) {
        // An ordinary prototype is where named lookups start while no
        // expando exists; any other [[Prototype]] leaves them to the runtime.
        heap.store_with(self.handle, proto, (), |body, proto, ()| {
            body.custom_proto = proto;
            body.lookup_start = proto
                .as_object()
                .filter(|_| body.expando.is_null())
                .unwrap_or_else(crate::object::JsObject::null);
        });
    }

    /// Record `prototype`, the view's realm-default [[Prototype]], as its
    /// lookup start, when the view has neither an override nor an expando.
    pub(crate) fn prove_default_lookup_start(
        self,
        heap: &mut otter_gc::GcHeap,
        prototype: crate::object::JsObject,
    ) {
        if heap.read_payload(self.handle, |body| {
            body.custom_proto.is_hole() && body.expando.is_null()
        }) {
            heap.store_field(self.handle, prototype, |body| &mut body.lookup_start);
        }
    }

    /// The proven lookup start, if any.
    #[must_use]
    pub(crate) fn lookup_start(self, heap: &otter_gc::GcHeap) -> Option<crate::object::JsObject> {
        heap.read_payload(self.handle, |body| {
            (!body.lookup_start.is_null()).then_some(body.lookup_start)
        })
    }

    /// Install / replace the lazy expando bag.
    pub fn set_expando(self, heap: &mut otter_gc::GcHeap, expando: crate::object::JsObject) {
        heap.store_with(self.handle, expando, (), |body, expando, ()| {
            body.expando = expando;
            // An own named property ends the shortcut past the view.
            body.lookup_start = crate::object::JsObject::null();
        });
    }

    /// Backing buffer.
    #[must_use]
    pub fn buffer(self, heap: &otter_gc::GcHeap) -> JsArrayBuffer {
        heap.read_payload(self.handle, |body| body.buffer)
    }

    /// Element kind. Cached on the wrapper for heap-free access.
    #[must_use]
    pub fn kind(self) -> TypedArrayKind {
        self.cached_kind
    }

    /// Byte offset into the backing buffer. `0` when the backing
    /// buffer is detached per §10.4.5.10 `IntegerIndexedObjectByteOffset`.
    #[must_use]
    pub fn byte_offset(self, heap: &otter_gc::GcHeap) -> usize {
        let (buffer, off) = heap.read_payload(self.handle, |body| (body.buffer, body.byte_offset));
        if buffer.is_detached(heap) {
            return 0;
        }
        off
    }

    /// Construction-time byte offset, ignoring detached state. Used
    /// by internal paths that already gate on `is_detached`.
    #[must_use]
    pub fn raw_byte_offset(self, heap: &otter_gc::GcHeap) -> usize {
        heap.read_payload(self.handle, |body| body.byte_offset)
    }

    #[inline]
    fn storage(self, heap: &otter_gc::GcHeap) -> IndexedView {
        heap.read_payload(self.handle, |body| body.indexed(self.cached_kind))
    }

    /// Element count. `0` for a detached or out-of-bounds view.
    #[must_use]
    pub fn length(self, heap: &otter_gc::GcHeap) -> usize {
        self.storage(heap).length(heap)
    }

    /// IsTypedArrayOutOfBounds — the view has a detached buffer, starts past
    /// its end, or has a fixed length extending past the current bytes.
    #[must_use]
    pub fn is_out_of_bounds(self, heap: &otter_gc::GcHeap) -> bool {
        let IndexedView { buffer, extent, .. } = self.storage(heap);
        buffer.attached_byte_length(heap).is_none_or(|bytes| {
            extent
                .length_in(bytes, self.cached_kind.bytes_per_element())
                .is_none()
        })
    }

    /// §23.2.5.1 — whether [[ArrayLength]] is AUTO (constructed over a
    /// resizable buffer without an explicit length).
    #[must_use]
    pub fn is_length_tracking(self, heap: &otter_gc::GcHeap) -> bool {
        heap.read_payload(self.handle, |body| body.length_tracking)
    }

    /// Construction-time element count, ignoring detached state and
    /// buffer shrinkage.
    #[must_use]
    pub fn raw_length(self, heap: &otter_gc::GcHeap) -> usize {
        heap.read_payload(self.handle, |body| body.length)
    }

    /// Byte length (`length * bytes_per_element`).
    #[must_use]
    pub fn byte_length(self, heap: &otter_gc::GcHeap) -> usize {
        self.length(heap) * self.cached_kind.bytes_per_element()
    }

    /// Read element `index`. Returns `Value::Undefined` for an
    /// out-of-range read or a detached buffer per §10.4.5.13
    /// `IntegerIndexedElementGet`.
    pub fn get(
        self,
        heap: &mut otter_gc::GcHeap,
        index: usize,
    ) -> Result<Value, otter_gc::OutOfMemory> {
        let Some(raw) = self.element_bits(heap, index) else {
            return Ok(Value::undefined());
        };
        self.cached_kind.decode_bits(heap, raw)
    }

    /// Write an already converted element. Invalid indices discard the write.
    pub fn set(self, heap: &mut otter_gc::GcHeap, index: usize, value: &Value) {
        let bits = self.cached_kind.encode_bits(heap, value);
        self.set_element_bits(heap, index, bits);
    }

    /// Element `index` as its raw little-endian bytes, zero-extended to 64
    /// bits, or `None` when the view does not cover the index. Unlike
    /// [`Self::get`] it decodes nothing, so a BigInt element allocates no body.
    #[must_use]
    pub fn element_bits(self, heap: &otter_gc::GcHeap, index: usize) -> Option<u64> {
        self.storage(heap).read(heap, index)
    }

    /// Store the low `bytes_per_element()` bytes of `bits` at element
    /// `index`, dropping the write where [`Self::set`] would.
    pub fn set_element_bits(self, heap: &mut otter_gc::GcHeap, index: usize, bits: u64) {
        self.storage(heap).write(heap, index, bits);
    }

    /// Identity comparison via GC handle offset.
    #[must_use]
    pub fn ptr_eq(self, other: Self) -> bool {
        self.handle == other.handle
    }

    /// Backing-pointer for cycle / identity sets.
    #[must_use]
    pub fn identity_addr(self) -> *const () {
        self.handle.offset() as usize as *const ()
    }

    /// Visit the embedded GC handle slot during root tracing.
    pub(crate) fn trace_handle(&mut self, visitor: &mut otter_gc::BodyTracer<'_>) {
        visitor.handle(&mut self.handle);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_preserves_view_buffer_and_null_prototype_without_cached_address() {
        use otter_gc::SafeTraceable;
        let mut heap = otter_gc::GcHeap::new().unwrap();
        let buffer = JsArrayBuffer::new(&mut heap, 16).unwrap();
        let view = JsTypedArray::new(&mut heap, buffer, TypedArrayKind::Uint16, 4, 3).unwrap();
        assert_eq!(view.custom_proto(&heap), None);
        view.set_custom_proto(&mut heap, Value::null());
        assert_eq!(view.custom_proto(&heap), Some(Value::null()));
        heap.read_resident(view.handle(), |body| {
            assert!(!body.data.is_null());
            let mut bytes = [0; size_of::<TypedArrayBodyGc>()];
            TypedArrayBodyGc::IMAGE_WRITER.unwrap()(body, &mut bytes);
            let offset = Value::array_buffer(body.buffer)
                .cell_handle()
                .unwrap()
                .offset();
            let buffer = &bytes[TYPED_ARRAY_BODY_BUFFER_OFFSET..][..8];
            assert_eq!(&buffer[..4], &0_u32.to_ne_bytes());
            assert_eq!(&buffer[4..], &offset.to_ne_bytes());
            let proto = std::mem::offset_of!(TypedArrayBodyGc, custom_proto);
            assert_eq!(&bytes[proto..][..8], &Value::null().to_bits().to_ne_bytes());
            assert_eq!(
                &bytes[TYPED_ARRAY_BODY_DATA_OFFSET..],
                &[0; size_of::<usize>()]
            );
        });
    }

    #[test]
    fn indexed_access_round_trips_each_width_without_touching_neighbors() {
        let mut heap = otter_gc::GcHeap::new().unwrap();
        let bits = 0xFEDC_BA98_7654_3210_u64;
        for kind in [
            TypedArrayKind::Uint8,
            TypedArrayKind::Int16,
            TypedArrayKind::Float32,
            TypedArrayKind::BigInt64,
        ] {
            let width = kind.bytes_per_element();
            let buffer = JsArrayBuffer::new(&mut heap, width * 4).unwrap();
            let view = JsTypedArray::new(&mut heap, buffer, kind, width, 2).unwrap();
            view.set_element_bits(&mut heap, 1, bits);
            view.set_element_bits(&mut heap, 2, u64::MAX);
            assert_eq!(view.element_bits(&heap, 2), None);
            assert_eq!(view.element_bits(&heap, usize::MAX), None);
            let mask = u64::MAX >> (8 * (8 - width));
            assert_eq!(view.element_bits(&heap, 1), Some(bits & mask));
            view.buffer(&heap).with_bytes(&heap, |bytes| {
                let mut expected = [0; 32];
                expected[2 * width..3 * width].copy_from_slice(&bits.to_le_bytes()[..width]);
                assert_eq!(bytes, &expected[..4 * width]);
            });
        }
    }

    #[test]
    fn partial_last_element_invalidates_only_the_fixed_view() {
        let mut bytes = [0; 11];
        let fixed = ViewExtent {
            offset: 4,
            length: 2,
            tracking: false,
        };
        let auto = ViewExtent {
            tracking: true,
            ..fixed
        };
        fixed.write(&mut bytes, 0, [1; 4]);
        auto.write(&mut bytes, 1, [2; 4]);
        assert_eq!(bytes, [0; 11]);
        auto.write(&mut bytes, 0, [3; 4]);
        let complete = auto.restrict(&bytes, 4);
        assert_eq!(complete, &[3; 4]);
        let kind = TypedArrayKind::Uint32;
        assert_eq!(super::read_bits(kind, complete, 0), Some(0x03030303));
        assert_eq!(super::read_bits(kind, complete, 1), None);
        let truncated = fixed.restrict(&bytes, 4);
        assert!(truncated.is_empty());
        assert_eq!(super::read_bits(kind, truncated, 0), None);
    }
}
