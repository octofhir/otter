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
//!
//! # Invariants
//! - The first body word identifies both the cell family and its immutable
//!   element kind. A moving collection preserves that word.
//! - A non-null data cache requires a fixed-length local buffer. Generated
//!   element access also proves the isolate's detach protector.
//!
//! # See also
//! - <https://tc39.es/ecma262/#sec-typedarray-objects>
//! - <https://tc39.es/ecma262/#sec-getvaluefrombuffer>
//! - <https://tc39.es/ecma262/#sec-setvaluefrombuffer>

use crate::Value;
use crate::bigint::BigIntValue;
use crate::number::{NumberValue, bitwise};

use super::array_buffer::JsArrayBuffer;

/// One of the concrete TypedArray element kinds.
///
/// Discriminants are stable so the compiler can encode a kind as
/// the leading [`Operand::ConstIndex`] payload of
/// [`Op::TypedArrayCall`] and the runtime can decode it via
/// [`Self::from_u32`].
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

    /// Decode `bytes_per_element()` bytes at `offset` into a
    /// JavaScript value per §6.2.10 `GetValueFromBuffer` (always
    /// little-endian for TypedArray indexed access).
    ///
    /// The BigInt-kind arms allocate a fresh body on `heap`; numeric
    /// kinds short-circuit without touching the heap.
    pub fn read(
        self,
        heap: &mut otter_gc::GcHeap,
        bytes: &[u8],
        offset: usize,
    ) -> Result<Value, otter_gc::OutOfMemory> {
        let bpe = self.bytes_per_element();
        if offset + bpe > bytes.len() {
            return match self {
                Self::BigInt64 | Self::BigUint64 => {
                    let handle = BigIntValue::from_i32(heap, 0)?;
                    Ok(Value::big_int(handle))
                }
                _ => Ok(Value::number_i32(0)),
            };
        }
        let slice = &bytes[offset..offset + bpe];
        Ok(match self {
            Self::Int8 => Value::number_i32(i8::from_le_bytes([slice[0]]) as i32),
            Self::Uint8 | Self::Uint8Clamped => Value::number_i32(slice[0] as i32),
            Self::Int16 => {
                let v = i16::from_le_bytes([slice[0], slice[1]]);
                Value::number_i32(v as i32)
            }
            Self::Uint16 => {
                let v = u16::from_le_bytes([slice[0], slice[1]]);
                Value::number_i32(v as i32)
            }
            Self::Int32 => {
                let v = i32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]);
                Value::number_i32(v)
            }
            Self::Uint32 => {
                let v = u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]);
                Value::number_f64(v as f64)
            }
            Self::Float16 => {
                let bits = u16::from_le_bytes([slice[0], slice[1]]);
                Value::number_f64(f16_bits_to_f64(bits))
            }
            Self::Float32 => {
                let v = f32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]);
                Value::number_f64(v as f64)
            }
            Self::Float64 => {
                let mut buf = [0u8; 8];
                buf.copy_from_slice(slice);
                Value::number_f64(f64::from_le_bytes(buf))
            }
            Self::BigInt64 => {
                let mut buf = [0u8; 8];
                buf.copy_from_slice(slice);
                let v = i64::from_le_bytes(buf);
                let handle = BigIntValue::from_i64(heap, v)?;
                Value::big_int(handle)
            }
            Self::BigUint64 => {
                let mut buf = [0u8; 8];
                buf.copy_from_slice(slice);
                let v = u64::from_le_bytes(buf);
                let handle = BigIntValue::from_u64(heap, v)?;
                Value::big_int(handle)
            }
        })
    }

    /// Encode `value` into the kind's element type and write it at
    /// `offset` per §6.2.10 `SetValueFromBuffer`. Out-of-range
    /// offsets silently no-op (the caller has already bounds-checked
    /// the index against `length`). The BigInt-kind arms clone the
    /// body payload out of `heap`; numeric kinds ignore the heap.
    pub fn write(self, heap: &otter_gc::GcHeap, bytes: &mut [u8], offset: usize, value: &Value) {
        let bpe = self.bytes_per_element();
        if offset + bpe > bytes.len() {
            return;
        }
        match self {
            Self::Int8 => {
                let n = number_to_int32(value, heap);
                bytes[offset] = (n as i8) as u8;
            }
            Self::Uint8 => {
                let n = number_to_int32(value, heap);
                bytes[offset] = n as u8;
            }
            Self::Uint8Clamped => {
                let n = to_uint8_clamp(value, heap);
                bytes[offset] = n;
            }
            Self::Int16 => {
                let n = number_to_int32(value, heap) as i16;
                bytes[offset..offset + 2].copy_from_slice(&n.to_le_bytes());
            }
            Self::Uint16 => {
                let n = number_to_int32(value, heap) as u16;
                bytes[offset..offset + 2].copy_from_slice(&n.to_le_bytes());
            }
            Self::Int32 => {
                let n = bitwise::to_int32(value_to_number(value, heap));
                bytes[offset..offset + 4].copy_from_slice(&n.to_le_bytes());
            }
            Self::Uint32 => {
                let n = bitwise::to_uint32(value_to_number(value, heap));
                bytes[offset..offset + 4].copy_from_slice(&n.to_le_bytes());
            }
            Self::Float16 => {
                let n = value_to_number(value, heap).as_f64();
                let bits = f64_to_f16_bits(n);
                bytes[offset..offset + 2].copy_from_slice(&bits.to_le_bytes());
            }
            Self::Float32 => {
                let n = value_to_number(value, heap).as_f64() as f32;
                bytes[offset..offset + 4].copy_from_slice(&n.to_le_bytes());
            }
            Self::Float64 => {
                let n = value_to_number(value, heap).as_f64();
                bytes[offset..offset + 8].copy_from_slice(&n.to_le_bytes());
            }
            Self::BigInt64 => {
                let n = value_to_bigint64(value, heap);
                bytes[offset..offset + 8].copy_from_slice(&n.to_le_bytes());
            }
            Self::BigUint64 => {
                let n = value_to_biguint64(value, heap);
                bytes[offset..offset + 8].copy_from_slice(&n.to_le_bytes());
            }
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

/// Reserved [`otter_gc::Traceable::TYPE_TAG`] for [`TypedArrayBodyGc`].
pub const TYPED_ARRAY_BODY_TYPE_TAG: u8 = 0x2b;

/// GC body for `Value::TypedArray` per ECMA-262 §23.2.
///
/// Mutators flip `expando` through [`otter_gc::GcHeap::with_payload`]
/// (no interior mutability in GC bodies).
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
    pub buffer: JsArrayBuffer,
    /// Byte offset into the backing buffer at construction time.
    pub byte_offset: usize,
    /// Element count at construction time.
    pub length: usize,
    /// Lazy expando bag for non-canonical-numeric own properties; the null
    /// handle until the first one is created, so generated code proves its
    /// absence by reading one zero word.
    pub expando: crate::object::JsObject,
    /// §10.1.2 [[SetPrototypeOf]] override — `None` means the
    /// per-kind `%TypedArray%.prototype` chain applies.
    pub custom_proto: Option<crate::Value>,
    /// The ordinary object every named lookup on this view starts at, once
    /// proven: no expando bag, and the view's [[Prototype]] is this object.
    /// The null handle leaves the lookup to the runtime.
    pub lookup_start: crate::object::JsObject,
    /// §23.2.5.1 — `true` when constructed over a resizable buffer
    /// without an explicit length: [[ArrayLength]] is AUTO and tracks
    /// the buffer's current byte length.
    pub length_tracking: bool,
    /// Cached element base (`buffer data + byte_offset`) for a view over a
    /// fixed-length local buffer, null otherwise. Such storage never moves,
    /// so the base stays valid until a detach, which first trips the
    /// isolate's detach protector; generated access trusts it only while
    /// that protector is intact.
    pub data: std::cell::Cell<*mut u8>,
}

/// Byte offset of [`TypedArrayBodyGc::data`] from the body start.
pub const TYPED_ARRAY_BODY_DATA_OFFSET: usize = std::mem::offset_of!(TypedArrayBodyGc, data);

impl otter_gc::trace::SeverRestoredPayload for TypedArrayBodyGc {
    /// A restored image carries another process's address: drop the cache,
    /// leaving access on the buffer-reading path.
    fn sever_restored_payload(&mut self) {
        self.data.set(std::ptr::null_mut());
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

impl otter_gc::SafeTraceable for TypedArrayBodyGc {
    const TYPE_TAG: u8 = TYPED_ARRAY_BODY_TYPE_TAG;
    const MAP_WORD: otter_gc::cell_map::MapWord = otter_gc::cell_map::MapWord::Variants {
        tag: TYPED_ARRAY_BODY_TYPE_TAG,
        count: TypedArrayKind::COUNT,
    };

    fn trace_slots_safe(&mut self, visitor: &mut otter_gc::raw::SlotVisitor<'_>) {
        // Forward to the buffer's GC handle so the backing ArrayBuffer
        // body survives the cycle.
        self.buffer.trace_value_slots(visitor);
        if !self.expando.is_null() {
            let p = &mut self.expando as *mut crate::object::JsObject as *mut otter_gc::raw::RawGc;
            visitor(p);
        }
        if let Some(proto) = &self.custom_proto {
            proto.trace_value_slots(visitor);
        }
        if !self.lookup_start.is_null() {
            let p =
                &mut self.lookup_start as *mut crate::object::JsObject as *mut otter_gc::raw::RawGc;
            visitor(p);
        }
    }
}

impl TypedArrayBodyGc {
    fn kind(&self) -> TypedArrayKind {
        TypedArrayKind::from_u32(self.map.variant()).expect("initialized typed array kind")
    }

    pub(crate) fn visit_function_ids(&self, visitor: &mut dyn FnMut(u32)) {
        if let Some(value) = &self.custom_proto {
            crate::code_liveness::visit_value(value, visitor);
        }
    }
}

/// 4-byte compressed GC handle to a [`TypedArrayBodyGc`]. `Copy`.
/// Packs into [`crate::Value`] under `TAG_PTR_OBJECT`.
pub type TypedArrayHandle = otter_gc::Gc<TypedArrayBodyGc>;

/// Allocate a TypedArray body on the GC heap.
///
/// # Errors
///
/// Surfaces [`otter_gc::OutOfMemory`] verbatim.
pub fn alloc_typed_array(
    heap: &mut otter_gc::GcHeap,
    buffer: JsArrayBuffer,
    kind: TypedArrayKind,
    byte_offset: usize,
    length: usize,
) -> Result<TypedArrayHandle, otter_gc::OutOfMemory> {
    // SAFETY: construction validated `byte_offset` inside the buffer.
    let data = buffer
        .fixed_data_base(heap)
        .map_or(std::ptr::null_mut(), |base| unsafe {
            base.add(byte_offset)
        });
    // A view is as short-lived as the code that makes it: born young, it
    // dies in the next scavenge unless something keeps it.
    heap.alloc(TypedArrayBodyGc {
        map: kind.cell_map(),
        buffer,
        byte_offset,
        length,
        length_tracking: false,
        expando: crate::object::JsObject::null(),
        custom_proto: None,
        lookup_start: crate::object::JsObject::null(),
        data: std::cell::Cell::new(data),
    })
}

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
        let handle = alloc_typed_array(heap, buffer, kind, byte_offset, length)?;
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
        heap.read_payload(self.handle, |body| body.custom_proto)
    }

    /// Install a [[SetPrototypeOf]] override (object / proxy / null).
    pub fn set_custom_proto(self, heap: &mut otter_gc::GcHeap, proto: crate::Value) {
        // An ordinary prototype is where named lookups start while no
        // expando exists; any other [[Prototype]] leaves them to the runtime.
        let start = proto
            .as_object()
            .filter(|_| self.expando(heap).is_none())
            .unwrap_or_else(crate::object::JsObject::null);
        heap.with_payload(self.handle, |body| {
            body.custom_proto = Some(proto);
            body.lookup_start = start;
        });
        heap.record_write(self.handle, &proto);
    }

    /// Record `prototype`, the view's realm-default [[Prototype]], as its
    /// lookup start, when the view has neither an override nor an expando.
    pub(crate) fn prove_default_lookup_start(
        self,
        heap: &mut otter_gc::GcHeap,
        prototype: crate::object::JsObject,
    ) {
        let proven = heap.with_payload(self.handle, |body| {
            if body.custom_proto.is_some() || !body.expando.is_null() {
                return false;
            }
            body.lookup_start = prototype;
            true
        });
        if proven {
            heap.record_write(self.handle, &crate::Value::object(prototype));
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
        let barrier = crate::Value::object(expando);
        heap.with_payload(self.handle, |body| {
            body.expando = expando;
            // An own named property ends the shortcut past the view.
            body.lookup_start = crate::object::JsObject::null();
        });
        heap.record_write(self.handle, &barrier);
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

    /// Element count. `0` when the backing buffer is detached.
    #[must_use]
    pub fn length(self, heap: &otter_gc::GcHeap) -> usize {
        let (buffer, off, len) = heap.read_payload(self.handle, |body| {
            (body.buffer, body.byte_offset, body.length)
        });
        if buffer.is_detached(heap) {
            return 0;
        }
        // Honour buffer shrinkage for resizable backing buffers: the
        // effective length clamps to whatever the backing buffer
        // currently holds at our offset.
        let bpe = self.cached_kind.bytes_per_element();
        let buf_bytes = buffer.byte_length(heap);
        if self.is_length_tracking(heap) {
            // §23.2.5.1 AUTO length — tracks the live buffer size in
            // both directions (grow and shrink).
            return buf_bytes.saturating_sub(off) / bpe;
        }
        // Fixed [[ArrayLength]]: IsTypedArrayOutOfBounds — a view that
        // no longer fits entirely within the (possibly shrunk) buffer
        // is out of bounds, reporting length 0 rather than a partial
        // clamp. A view that still fits keeps its full length.
        let needed = off.saturating_add(len.saturating_mul(bpe));
        if off > buf_bytes || needed > buf_bytes {
            return 0;
        }
        len
    }

    /// IsTypedArrayOutOfBounds — `true` when the view no longer fits
    /// inside its backing buffer (detached, offset past the end, or a
    /// fixed-length view whose end exceeds a shrunk resizable buffer).
    #[must_use]
    pub fn is_out_of_bounds(self, heap: &otter_gc::GcHeap) -> bool {
        let (buffer, off, len) = heap.read_payload(self.handle, |body| {
            (body.buffer, body.byte_offset, body.length)
        });
        if buffer.is_detached(heap) {
            return true;
        }
        let buf_bytes = buffer.byte_length(heap);
        if self.is_length_tracking(heap) {
            return off > buf_bytes;
        }
        let bpe = self.cached_kind.bytes_per_element();
        off > buf_bytes || off.saturating_add(len.saturating_mul(bpe)) > buf_bytes
    }

    /// §23.2.5.1 — whether [[ArrayLength]] is AUTO (constructed over a
    /// resizable buffer without an explicit length).
    #[must_use]
    pub fn is_length_tracking(self, heap: &otter_gc::GcHeap) -> bool {
        heap.read_payload(self.handle, |body| body.length_tracking)
    }

    /// Flip [[ArrayLength]] to AUTO. Called by the constructor path
    /// when the length argument is absent over a resizable buffer.
    pub fn set_length_tracking(self, heap: &mut otter_gc::GcHeap) {
        heap.with_payload(self.handle, |body| {
            body.length_tracking = true;
            body.data.set(std::ptr::null_mut());
        });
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
        if self.buffer(heap).is_detached(heap) || index >= self.length(heap) {
            return Ok(Value::undefined());
        }
        let bpe = self.cached_kind.bytes_per_element();
        let (buffer, off) = heap.read_payload(self.handle, |body| (body.buffer, body.byte_offset));
        let offset = off + index * bpe;
        let mut snapshot = [0u8; 8];
        let present = buffer.with_bytes(heap, |bytes| {
            if offset + bpe <= bytes.len() {
                snapshot[..bpe].copy_from_slice(&bytes[offset..offset + bpe]);
                true
            } else {
                false
            }
        });
        if present {
            self.cached_kind.read(heap, &snapshot[..bpe], 0)
        } else {
            Ok(Value::undefined())
        }
    }

    /// Fast `Uint8Array` indexed read for byte-copy hot paths.
    #[must_use]
    pub fn get_uint8_value(self, heap: &otter_gc::GcHeap, index: usize) -> Option<Value> {
        if self.cached_kind != TypedArrayKind::Uint8
            || self.buffer(heap).is_detached(heap)
            || index >= self.length(heap)
        {
            return None;
        }
        let (buffer, off) = heap.read_payload(self.handle, |body| (body.buffer, body.byte_offset));
        let offset = off + index;
        buffer.with_bytes(heap, |bytes| {
            bytes
                .get(offset)
                .map(|byte| Value::number(crate::number::NumberValue::from_f64(f64::from(*byte))))
        })
    }

    /// Write `value` at element `index`. Out-of-range indices and
    /// detached buffers silently drop the write per §10.4.5.14
    /// `IntegerIndexedElementSet`.
    pub fn set(self, heap: &mut otter_gc::GcHeap, index: usize, value: &Value) {
        if self.buffer(heap).is_detached(heap) || index >= self.length(heap) {
            return;
        }
        let bpe = self.cached_kind.bytes_per_element();
        let (buffer, off) = heap.read_payload(self.handle, |body| (body.buffer, body.byte_offset));
        let offset = off + index * bpe;
        let kind = self.cached_kind;
        // Convert the Value to a raw byte snapshot first (BigInt
        // writes only need read access to the source body), then
        // commit under exclusive heap access.
        let mut staging = [0u8; 8];
        kind.write(heap, &mut staging[..bpe], 0, value);
        buffer.with_bytes_mut(heap, |bytes| {
            if offset + bpe <= bytes.len() {
                bytes[offset..offset + bpe].copy_from_slice(&staging[..bpe]);
            }
        });
    }

    /// Element `index` as its raw little-endian bytes, zero-extended to 64
    /// bits, or `None` when the view does not cover the index. Unlike
    /// [`Self::get`] it decodes nothing, so a BigInt element allocates no
    /// body.
    #[must_use]
    pub fn element_bits(self, heap: &otter_gc::GcHeap, index: usize) -> Option<u64> {
        if self.buffer(heap).is_detached(heap) || index >= self.length(heap) {
            return None;
        }
        let bpe = self.cached_kind.bytes_per_element();
        let (buffer, off) = heap.read_payload(self.handle, |body| (body.buffer, body.byte_offset));
        let offset = off + index * bpe;
        buffer.with_bytes(heap, |bytes| {
            let mut raw = [0u8; 8];
            raw[..bpe].copy_from_slice(bytes.get(offset..offset + bpe)?);
            Some(u64::from_le_bytes(raw))
        })
    }

    /// Store the low `bytes_per_element()` bytes of `bits` at element
    /// `index`, dropping the write where [`Self::set`] would.
    pub fn set_element_bits(self, heap: &mut otter_gc::GcHeap, index: usize, bits: u64) {
        if self.buffer(heap).is_detached(heap) || index >= self.length(heap) {
            return;
        }
        let bpe = self.cached_kind.bytes_per_element();
        let (buffer, off) = heap.read_payload(self.handle, |body| (body.buffer, body.byte_offset));
        let offset = off + index * bpe;
        buffer.with_bytes_mut(heap, |bytes| {
            if let Some(slot) = bytes.get_mut(offset..offset + bpe) {
                slot.copy_from_slice(&bits.to_le_bytes()[..bpe]);
            }
        });
    }

    /// Fast `Uint8Array` indexed write for byte-copy hot paths.
    ///
    /// Returns `true` when the write was fully handled.
    pub fn set_uint8_value(self, heap: &mut otter_gc::GcHeap, index: usize, value: &Value) -> bool {
        if self.cached_kind != TypedArrayKind::Uint8
            || self.buffer(heap).is_detached(heap)
            || index >= self.length(heap)
        {
            return false;
        }
        let n = number_to_int32(value, heap) as u8;
        let (buffer, off) = heap.read_payload(self.handle, |body| (body.buffer, body.byte_offset));
        let offset = off + index;
        buffer.with_bytes_mut(heap, |bytes| {
            if let Some(slot) = bytes.get_mut(offset) {
                *slot = n;
            }
        });
        true
    }

    /// Fast `Uint8Array` indexed write when the input is already a Number.
    pub fn set_uint8_number(
        self,
        heap: &mut otter_gc::GcHeap,
        index: usize,
        number: crate::number::NumberValue,
    ) -> bool {
        if self.cached_kind != TypedArrayKind::Uint8
            || self.buffer(heap).is_detached(heap)
            || index >= self.length(heap)
        {
            return false;
        }
        let n = bitwise::to_int32(number) as u8;
        let (buffer, off) = heap.read_payload(self.handle, |body| (body.buffer, body.byte_offset));
        let offset = off + index;
        buffer.with_bytes_mut(heap, |bytes| {
            if let Some(slot) = bytes.get_mut(offset) {
                *slot = n;
            }
        });
        true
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
    pub fn trace_value_slots(&self, visitor: &mut otter_gc::raw::SlotVisitor<'_>) {
        let p = &self.handle as *const TypedArrayHandle as *mut otter_gc::raw::RawGc;
        visitor(p);
    }
}
