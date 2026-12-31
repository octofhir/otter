//! `Map`, `Set`, `WeakMap`, `WeakSet` collection value types.
//!
//! `Map` and `Set` preserve insertion order (ECMA-262 §24.1 /
//! §24.2). `WeakMap` and `WeakSet` accept object keys and
//! unregistered symbol keys. All entries in weak collections flow through
//! ephemeron tables: values are marked only when their key is
//! already reachable through another path.
//!
//! # Contents
//! - [`JsMap`] — insertion-ordered associative store.
//! - [`JsSet`] — insertion-ordered unique-element store.
//! - [`JsWeakMap`] — GC-managed weak map.
//! - [`JsWeakSet`] — GC-managed weak set.
//! - [`MapKey`] — equality key used by `JsMap`/`JsSet`. Implements
//!   ECMA-262 SameValueZero so `+0` / `-0` collapse and `NaN`
//!   matches itself.
//!
//! # Invariants
//! - Strong tables keep each key in one traced slot. Sets omit the mapped
//!   value, while maps retain the generated-code key and value offsets.
//! - Images encode each ordered record at those same field offsets, including
//!   the collision link and tombstone flags.
//! - A hole denotes an absent prototype override, preserving explicit null
//!   and undefined. An absent property bag uses a null compressed edge.
//! - Table replacement and expando installation publish into direct fields
//!   from traced roots after the final allocating operation.
//! - A single table probe resolves both duplicates and free capacity for
//!   Map and Set. Only a full or absent table enters reservation.
//! - Reservation forwards pending keys and values through exclusive slots.
//!   Lookup keys and barriers use the post-reservation identities.
//! - `JsMap::set` / `JsSet::add` preserve insertion order; updating
//!   an existing key does not change its position.
//! - A host-frozen [`JsSet`] keeps its insertion snapshot immutable even when
//!   its mutators are invoked through `%Set.prototype%` directly.
//! - Two `JsMap` handles cloned from the same heap object share
//!   storage — both observe subsequent mutations.
//! - A capacity reservation may run moving GC. Map/Set insertion roots mutable
//!   key/value slots and derives `MapKey` plus write-barrier operands only
//!   after that reservation returns.
//! - `JsWeakMap` / `JsWeakSet` reject values that cannot be held weakly with
//!   [`CollectionError::NonObjectKey`].
//! - Relocating a strong key rebuilds its index under the tracing borrow.
//!   Weak tables rebuild lazily with exclusive heap access. Each collection
//!   owns one private table, lent by its owner during the stopped weak walk.
//! - WeakMap values lend a temporary offset after rebasing any captured cage
//!   prefix. Updated offsets are committed before the next entry is visited.
//!
//! # See also
//! - <https://tc39.es/ecma262/#sec-map-objects>
//! - <https://tc39.es/ecma262/#sec-set-objects>
//! - <https://tc39.es/ecma262/#sec-weakmap-objects>
//! - <https://tc39.es/ecma262/#sec-weakset-objects>
//! - <https://tc39.es/ecma262/#sec-samevaluezero>

use crate::Value;
use crate::heap_read::{CurrentMutation as _, CurrentPayload as _, RootCurrent as _};
use crate::string::JsString;
use crate::symbol::JsSymbol;
use otter_gc::BodyTracer;
use otter_gc::heap::PendingRoots;
use otter_gc::raw::LocalTransfer as _;

/// Reserved [`otter_gc::SafeTraceable::TYPE_TAG`] for [`MapBody`].
pub const MAP_BODY_TYPE_TAG: u8 = 0x13;

/// Reserved [`otter_gc::SafeTraceable::TYPE_TAG`] for [`SetBody`].
pub const SET_BODY_TYPE_TAG: u8 = 0x14;

/// Reserved [`otter_gc::SafeTraceable::TYPE_TAG`] for [`WeakMapBody`].
pub const WEAK_MAP_BODY_TYPE_TAG: u8 = 0x15;

/// Reserved [`otter_gc::SafeTraceable::TYPE_TAG`] for [`WeakSetBody`].
pub const WEAK_SET_BODY_TYPE_TAG: u8 = 0x16;

/// Reserved [`otter_gc::SafeTraceable::TYPE_TAG`] for a `Map`'s entry table.
pub const MAP_TABLE_BODY_TYPE_TAG: u8 = 0x34;
/// Reserved [`otter_gc::SafeTraceable::TYPE_TAG`] for a `Set`'s entry table.
pub const SET_TABLE_BODY_TYPE_TAG: u8 = 0x35;

pub mod table;
pub(crate) mod weak_table;

/// Equality key for [`JsMap`] / [`JsSet`].
///
/// Implements ECMA-262 SameValueZero (§7.2.12): `+0` and `-0` map
/// to the same key, `NaN` matches itself, strings compare by
/// content, symbols compare by identity, migrated GC objects compare
/// by heap identity, and remaining callable shapes fall back to the
/// originating [`Value`] identity comparison.
///
/// The structural projection in [`MapKey::from_value`] normalises
/// `-0.0 → 0.0` so the equality + hashing paths can stay branch-free
/// on the hot insertion / lookup path. The canonical reference
/// implementation is [`crate::abstract_ops::same_value_zero`]; the
/// two paths agree element-for-element.
///
/// # See also
/// - <https://tc39.es/ecma262/#sec-samevaluezero>
/// - [`crate::abstract_ops::same_value_zero`]
#[derive(Debug, Clone)]
pub enum MapKey {
    /// `undefined` — singleton.
    Undefined,
    /// `null` — singleton.
    Null,
    /// `true` / `false`.
    Boolean(bool),
    /// IEEE-754 with SameValueZero collapsing (`+0`/`-0` map to the
    /// same key; `NaN` matches itself).
    Number(f64),
    /// BigInts compare by numeric value; the second field is their value
    /// hash.
    BigInt(crate::bigint::BigIntValue, u64),
    /// Strings compare by code-unit content; the second field is their
    /// content hash.
    String(JsString, u32),
    /// Symbols compare by handle identity.
    Symbol(JsSymbol),
    /// The original [`Value`] for the object key — kept so iteration
    /// can hand back the live key reference and the moving collector can
    /// rewrite the key slot in place.
    ObjectValue(Value),
}

impl MapKey {
    /// Project a [`Value`] into its [`MapKey`] form.
    ///
    /// # Algorithm
    /// 1. Primitives map to a structural variant (number normalises
    ///    `-0.0 → 0.0`).
    /// 2. Object-shaped values map to [`MapKey::ObjectValue`] so the key is a
    ///    traced slot. This keeps identity stable across young-generation
    ///    relocation.
    pub fn from_value(value: &Value, heap: &otter_gc::GcHeap) -> Self {
        if value.is_undefined() {
            MapKey::Undefined
        } else if value.is_null() {
            MapKey::Null
        } else if let Some(b) = value.as_boolean() {
            MapKey::Boolean(b)
        } else if let Some(n) = value.as_number() {
            let f = n.as_f64();
            // SameValueZero: collapse −0 to +0; preserve NaN bits.
            let normalised = if f == 0.0 { 0.0 } else { f };
            MapKey::Number(normalised)
        } else if let Some(b) = value.as_big_int() {
            MapKey::BigInt(b, b.content_hash(heap))
        } else if let Some(s) = value.as_string(heap) {
            MapKey::String(s, s.peek_content_hash(heap))
        } else if let Some(s) = value.as_symbol(heap) {
            MapKey::Symbol(s)
        } else {
            // Object-shaped values map to ObjectValue (identity).
            MapKey::ObjectValue(*value)
        }
    }
}

impl MapKey {
    /// SameValueZero comparison for two projected keys. Strings
    /// compare by code-unit content (heap-aware); other variants use
    /// the same structural rules as the original `PartialEq` impl
    /// (retired with Phase B because string equality could not be
    /// expressed heap-free).
    #[must_use]
    pub fn matches(&self, other: &Self, heap: &otter_gc::GcHeap) -> bool {
        match (self, other) {
            (MapKey::Undefined, MapKey::Undefined) => true,
            (MapKey::Null, MapKey::Null) => true,
            (MapKey::Boolean(a), MapKey::Boolean(b)) => a == b,
            (MapKey::Number(a), MapKey::Number(b)) => {
                if a.is_nan() && b.is_nan() {
                    true
                } else {
                    a == b
                }
            }
            (MapKey::BigInt(a, a_hash), MapKey::BigInt(b, b_hash)) => {
                a_hash == b_hash && a.numeric_eq(*b, heap)
            }
            (MapKey::String(a, a_hash), MapKey::String(b, b_hash)) => {
                a_hash == b_hash && a.equals(*b, heap)
            }
            (MapKey::Symbol(a), MapKey::Symbol(b)) => a.ptr_eq(*b),
            (MapKey::ObjectValue(a), MapKey::ObjectValue(b)) => a == b,
            _ => false,
        }
    }
}

/// Failure modes for collection mutations.
#[derive(Debug, Clone, thiserror::Error)]
#[non_exhaustive]
pub enum CollectionError {
    /// Receiver is not the expected collection kind.
    #[error("collection method called on non-{expected} receiver")]
    BadReceiver {
        /// Expected JS-visible name (`"Map"` / `"WeakSet"` / …).
        expected: &'static str,
    },
    /// `WeakMap` / `WeakSet` rejects keys that cannot be held weakly.
    #[error("WeakMap / WeakSet keys must be objects or unregistered symbols")]
    NonObjectKey,
    /// Allocation or accounting failed while growing collection storage.
    #[error("out of memory: requested {requested_bytes} bytes, heap limit {heap_limit_bytes}")]
    OutOfMemory {
        /// Bytes requested.
        requested_bytes: u64,
        /// Heap cap (`0` = unlimited).
        heap_limit_bytes: u64,
    },
}

impl From<otter_gc::OutOfMemory> for CollectionError {
    fn from(err: otter_gc::OutOfMemory) -> Self {
        Self::OutOfMemory {
            requested_bytes: err.requested_bytes(),
            heap_limit_bytes: err.heap_limit_bytes(),
        }
    }
}

/// JS `Map` — ordered associative store.
///
/// Cloning shares storage. Storage is an insertion-ordered raw list
/// with tombstones for deleted entries, matching the spec's
/// `[[MapData]]` list so active iterators and `forEach` observe
/// deletes, clears, and later additions correctly.
pub type JsMap = otter_gc::Gc<MapBody>;

const COLLECTION_JIT_FLAG_PROTO_OVERRIDE: u32 = 1 << 0;
const COLLECTION_JIT_FLAG_EXPANDO: u32 = 1 << 1;
const SET_JIT_FLAG_READONLY: u32 = 1 << 2;

fn update_prototype_guard(flags: &mut u32, proto: Value) {
    if proto.is_hole() {
        *flags &= !COLLECTION_JIT_FLAG_PROTO_OVERRIDE;
    } else {
        *flags |= COLLECTION_JIT_FLAG_PROTO_OVERRIDE;
    }
}

#[derive(Debug, otter_macros::Pelt)]
#[pelt(tag = MAP_BODY_TYPE_TAG, value_cell, image_scalars)]
#[repr(C)]
/// GC-allocated storage backing every [`JsMap`] handle.
pub struct MapBody {
    /// Map word: this value cell's type, at body offset 0.
    pub(crate) map: otter_gc::cell_map::TypeMap<MAP_BODY_TYPE_TAG>,
    /// Machine-readable receiver guard flags for baseline method ICs.
    ///
    /// Bit 0 means the Map has an explicit prototype override. Bit 1 means it
    /// has an ordinary expando bag that may shadow prototype methods. The
    /// canonical fast path requires both bits to be zero and falls back to the
    /// full method path otherwise.
    #[pelt(skip)]
    jit_guard_flags: u32,
    /// Insertion-ordered `[[MapData]]` and its collision chains, in one
    /// GC body so the map owns nothing outside the heap. Null until the
    /// first insertion.
    table: table::TableHandle<MapEntry>,
    /// Lazy ordinary own-property bag. Maps are ordinary extensible
    /// objects, so `m.x = 1` / `Object.defineProperty(m, …)` install here
    /// (the `[[MapData]]` entries are NOT own properties).
    expando: crate::object::JsObject,
    prototype_override: Value,
}

impl Default for MapBody {
    fn default() -> Self {
        Self {
            map: otter_gc::cell_map::TypeMap::NEW,
            jit_guard_flags: 0,
            table: otter_gc::Gc::null(),
            expando: crate::object::JsObject::null(),
            prototype_override: Value::hole(),
        }
    }
}

impl MapBody {
    pub(crate) fn visit_function_ids(&self, visitor: &mut dyn FnMut(u32)) {
        crate::code_liveness::visit_value(&self.prototype_override, visitor);
    }
}

pub(crate) const MAP_BODY_JIT_GUARD_FLAGS_OFFSET: usize =
    std::mem::offset_of!(MapBody, jit_guard_flags);

const _: () = assert!(MAP_BODY_JIT_GUARD_FLAGS_OFFSET.is_multiple_of(4));

pub(crate) type MapEntry = OrderedEntry<1>;
pub(crate) type SetEntry = OrderedEntry<0>;

/// One inline value for Map, zero for Set. The key owns the sole identity
/// used by tracing, SameValueZero and insertion-order iteration.
#[derive(Debug, Clone, Copy)]
#[repr(C)]
pub(crate) struct OrderedEntry<const N: usize> {
    /// Original key value. The compact entry keeps the spec value once rather
    /// than duplicating its potentially large [`MapKey`] projection.
    key: Value,
    values: [Value; N],
    /// Stable structural hash for indexed keys. Meaningful only when
    /// [`MAP_ENTRY_INDEXED`] is set.
    hash: u64,
    /// Next entry in the same bucket, or [`table::EMPTY`]. The chain
    /// lives in the entries themselves so the table needs no side index.
    next: u32,
    /// Compact liveness/indexability bits with a stable generated-code layout.
    flags: u32,
}

const MAP_ENTRY_LIVE: u32 = 1 << 0;
const MAP_ENTRY_INDEXED: u32 = 1 << 1;
/// The key is an object hashed by its current address, not by `hash`.
const MAP_ENTRY_IDENTITY: u32 = 1 << 2;

pub(crate) const MAP_BODY_TABLE_OFFSET: usize = std::mem::offset_of!(MapBody, table);
pub(crate) const MAP_ENTRY_KEY_OFFSET: usize = std::mem::offset_of!(MapEntry, key);
pub(crate) const MAP_ENTRY_VALUE_OFFSET: usize = std::mem::offset_of!(MapEntry, values);
pub(crate) const MAP_ENTRY_NEXT_OFFSET: usize = std::mem::offset_of!(MapEntry, next);
pub(crate) const MAP_ENTRY_FLAGS_OFFSET: usize = std::mem::offset_of!(MapEntry, flags);
pub(crate) const MAP_ENTRY_SIZE: usize = std::mem::size_of::<MapEntry>();
pub(crate) const MAP_ENTRY_LIVE_FLAG: u32 = MAP_ENTRY_LIVE;

const _: () = assert!(MAP_ENTRY_SIZE == 32);
const _: () = assert!(MAP_ENTRY_KEY_OFFSET == 0);
const _: () = assert!(MAP_ENTRY_VALUE_OFFSET == 8);
const _: () = assert!(MAP_ENTRY_NEXT_OFFSET == 24);
const _: () = assert!(MAP_ENTRY_FLAGS_OFFSET == 28);

const _: () = assert!(std::mem::align_of::<MapEntry>() >= std::mem::align_of::<usize>());

const _: () = assert!(std::mem::size_of::<SetEntry>() == 24);

impl<const N: usize> otter_gc::trace::ImageScalar for OrderedEntry<N> {
    fn write_image_scalar(&self, dst: &mut [u8]) {
        use std::mem::offset_of;
        let Self {
            key,
            values,
            hash,
            next,
            flags,
        } = self;
        key.write_image_at(dst, offset_of!(Self, key));
        values.write_image_at(dst, offset_of!(Self, values));
        hash.write_image_at(dst, offset_of!(Self, hash));
        next.write_image_at(dst, offset_of!(Self, next));
        flags.write_image_at(dst, offset_of!(Self, flags));
    }
}

impl<const N: usize> table::TableEntry for OrderedEntry<N> {
    const TABLE_TYPE_TAG: u8 = match N {
        0 => SET_TABLE_BODY_TYPE_TAG,
        1 => MAP_TABLE_BODY_TYPE_TAG,
        _ => panic!("invalid ordered table arity"),
    };

    fn live_entry(&self) -> bool {
        self.is_live()
    }

    fn trace_entry(&mut self, visitor: &mut BodyTracer<'_>) {
        if self.is_live() {
            self.key.trace_body(visitor);
            for value in &mut self.values {
                value.trace_body(visitor);
            }
        }
    }

    fn visit_function_ids(&self, visitor: &mut dyn FnMut(u32)) {
        if self.is_live() {
            crate::code_liveness::visit_value(&self.key, visitor);
            for value in &self.values {
                crate::code_liveness::visit_value(value, visitor);
            }
        }
    }

    fn entry_hash(&self) -> Option<u64> {
        if self.flags & MAP_ENTRY_IDENTITY != 0 {
            return Some(identity_key_hash(self.key));
        }
        (self.flags & MAP_ENTRY_INDEXED != 0).then_some(self.hash)
    }

    fn identity_key(&self) -> Option<u64> {
        (self.flags & MAP_ENTRY_IDENTITY != 0).then(|| self.key.to_bits())
    }

    fn next(&self) -> u32 {
        self.next
    }

    fn set_next(&mut self, next: u32) {
        self.next = next;
    }

    fn vacant() -> Self {
        Self {
            key: Value::hole(),
            values: [Value::hole(); N],
            hash: 0,
            next: table::EMPTY,
            flags: 0,
        }
    }
}

impl<const N: usize> otter_gc::GcStore for OrderedEntry<N> {
    fn visit_gc_edges(&self, visitor: &mut (impl FnMut(otter_gc::GcEdge) + ?Sized)) {
        self.key.visit_gc_edges(visitor);
        self.values.as_slice().visit_gc_edges(visitor);
    }
}

/// CanonicalizeKeyedCollectionKey (§24.5.1) on insertion. Values returned by
/// keys(), entries() and forEach must expose +0 even when the first key was -0.
fn insertion_key(key: Value) -> Value {
    if key.to_bits() == Value::number_f64(-0.0).to_bits() {
        Value::number_i32(0)
    } else {
        key
    }
}

impl<const N: usize> OrderedEntry<N> {
    fn live(key_hash: MapKey, key: Value, values: [Value; N]) -> Self {
        let hash = map_key_hash(&key_hash);
        let identity = matches!(key_hash, MapKey::ObjectValue(_));
        Self {
            key: insertion_key(key),
            values,
            hash: hash.unwrap_or(0),
            next: table::EMPTY,
            flags: MAP_ENTRY_LIVE
                | (u32::from(hash.is_some()) * MAP_ENTRY_INDEXED)
                | (u32::from(identity) * MAP_ENTRY_IDENTITY),
        }
    }

    fn append_to(self, heap: &mut otter_gc::GcHeap, table: table::TableHandle<Self>) {
        heap.store_with(table, self, (), |body, entry, ()| {
            body.push(entry);
        });
    }

    fn is_live(&self) -> bool {
        self.flags & MAP_ENTRY_LIVE != 0
    }

    fn key_matches(&self, key: &MapKey, heap: &otter_gc::GcHeap) -> bool {
        self.is_live() && MapKey::from_value(&self.key, heap).matches(key, heap)
    }
}

impl MapEntry {
    fn pair(&self) -> Option<(Value, Value)> {
        self.is_live().then_some((self.key, self.values[0]))
    }
}

/// A collection keeps its entries in an independent old-space cell. Every
/// borrow and every insertion barrier belongs to that cell.
fn read_table<E: table::TableEntry, R: Default>(
    heap: &otter_gc::GcHeap,
    table: table::TableHandle<E>,
    read: impl FnOnce(&table::OrderedTableBody<E>) -> R,
) -> R {
    if table.is_null() {
        R::default()
    } else {
        heap.read_payload(table, read)
    }
}

/// Structural or current object identity hash. Symbols use a linear scan.
///
/// `NaN` collapses to a single canonical hash so all `NaN` keys land in the
/// same bucket (SameValueZero treats them equal); `-0`/`+0` were already
/// collapsed in [`MapKey::from_value`]. Strings use the content hash
/// [`MapKey::from_value`] recorded. The final avalanche is required because ordered
/// tables select a bucket from the low hash bits: adjacent integral doubles
/// differ mainly in their high IEEE-754 bits and otherwise collapse into one
/// small-table bucket. Heap-independent by construction.
fn map_key_hash(key: &MapKey) -> Option<u64> {
    let mut hash = 0;
    match key {
        MapKey::Undefined => hash = fx_hash_word(hash, 0),
        MapKey::Null => hash = fx_hash_word(hash, 1),
        MapKey::Boolean(b) => {
            hash = fx_hash_word(hash, 2);
            hash = fx_hash_word(hash, u64::from(*b));
        }
        MapKey::Number(f) => {
            hash = fx_hash_word(hash, MAP_NUMBER_HASH_TAG);
            let bits = if f.is_nan() {
                f64::NAN.to_bits()
            } else {
                f.to_bits()
            };
            hash = fx_hash_word(hash, bits);
        }
        MapKey::String(_, string_hash) => {
            hash = fx_hash_word(hash, 4);
            hash = fx_hash_word(hash, u64::from(*string_hash));
        }
        MapKey::BigInt(_, value_hash) => {
            hash = fx_hash_word(hash, 5);
            hash = fx_hash_word(hash, *value_hash);
        }
        MapKey::ObjectValue(value) => return Some(identity_key_hash(*value)),
        MapKey::Symbol(_) => return None,
    }
    Some(avalanche_map_hash(hash.rotate_left(26)))
}

/// Hash of an object key by its current address. A collection that moves
/// the object rebuilds its table's chains before shared lookup resumes.
fn identity_key_hash(key: Value) -> u64 {
    avalanche_map_hash(fx_hash_word(fx_hash_word(0, 6), key.to_bits()).rotate_left(26))
}

pub(crate) const MAP_FX_HASH_MULTIPLIER: u64 = 0xf135_7aea_2e62_a9c5;
pub(crate) const MAP_HASH_AVALANCHE_1: u64 = 0xff51_afd7_ed55_8ccd;
pub(crate) const MAP_HASH_AVALANCHE_2: u64 = 0xc4ce_b9fe_1a85_ec53;
pub(crate) const MAP_NUMBER_HASH_TAG: u64 = 3;

#[inline]
fn fx_hash_word(hash: u64, word: u64) -> u64 {
    hash.wrapping_add(word).wrapping_mul(MAP_FX_HASH_MULTIPLIER)
}

/// Spread every input bit into the low bits consumed by
/// [`table::OrderedTableBody`].
#[inline]
fn avalanche_map_hash(mut hash: u64) -> u64 {
    hash ^= hash >> 33;
    hash = hash.wrapping_mul(MAP_HASH_AVALANCHE_1);
    hash ^= hash >> 33;
    hash = hash.wrapping_mul(MAP_HASH_AVALANCHE_2);
    hash ^ (hash >> 33)
}

/// Locate the live entry index for `key` in `body`.
///
/// Indexable keys probe one collision chain and verify the stored key.
/// Symbols use a linear scan. The physical index is valid until the next
/// structural mutation; live iterators keep insertion numbers instead.
fn find_entry<const N: usize>(
    table: &table::OrderedTableBody<OrderedEntry<N>>,
    key: &MapKey,
    heap: &otter_gc::GcHeap,
) -> Option<usize> {
    let entries = table.entries();
    let Some(hash) = map_key_hash(key) else {
        return entries.iter().position(|e| e.key_matches(key, heap));
    };
    let mut current = table.bucket_head(hash);
    while current != table::EMPTY {
        let index = current as usize;
        let entry = entries.get(index)?;
        let matches = match key {
            // Address hashes are rebuilt from the traced key after movement.
            MapKey::ObjectValue(key) => entry.key == *key,
            _ if entry.hash != hash => false,
            MapKey::String(key, _) => entry
                .key
                .as_string(heap)
                .is_some_and(|stored| stored.equals(*key, heap)),
            _ => entry.key_matches(key, heap),
        };
        if matches {
            return Some(index);
        }
        current = entry.next;
    }
    None
}

fn delete_entry<const N: usize>(
    heap: &mut otter_gc::GcHeap,
    table: table::TableHandle<OrderedEntry<N>>,
    key: MapKey,
) -> bool {
    let Some(index) = read_table(heap, table, |body| find_entry(body, &key, heap)) else {
        return false;
    };
    heap.edit_current(table, (index, map_key_hash(&key)), |body, (index, hash)| {
        body.delete(index, hash)
    });
    true
}

/// Allocate a fresh empty `Map`.
pub fn alloc_map(heap: &mut otter_gc::GcHeap) -> Result<JsMap, otter_gc::OutOfMemory> {
    heap.alloc_old(MapBody::default())
}

/// Allocate a fresh empty `Map` while exposing caller-owned roots.
pub(crate) fn alloc_map_with_roots(
    heap: &mut otter_gc::GcHeap,
    external_visit: &mut PendingRoots<'_>,
) -> Result<JsMap, otter_gc::OutOfMemory> {
    heap.alloc_with_roots(MapBody::default(), external_visit)
}

pub(crate) fn map_prototype_override(map: JsMap, heap: &otter_gc::GcHeap) -> Option<Value> {
    heap.read_payload(map, |body| {
        (!body.prototype_override.is_hole()).then_some(body.prototype_override)
    })
}

pub(crate) fn set_map_prototype_override(
    map: JsMap,
    heap: &mut otter_gc::GcHeap,
    proto: Option<Value>,
) {
    heap.store_with(
        map,
        proto.unwrap_or_else(Value::hole),
        (),
        |body, proto, ()| {
            update_prototype_guard(&mut body.jit_guard_flags, proto);
            body.prototype_override = proto;
        },
    );
}

/// Ordinary own-property bag for a Map, if materialized.
pub(crate) fn map_expando(map: JsMap, heap: &otter_gc::GcHeap) -> Option<crate::object::JsObject> {
    heap.read_payload(map, |body| {
        (!body.expando.is_null()).then_some(body.expando)
    })
}

pub(crate) fn map_expando_fields() -> crate::property_dispatch::ExpandoFields<MapBody> {
    crate::property_dispatch::ExpandoFields {
        bag: otter_gc::gc_field!(MapBody, expando),
        guard: Some((
            otter_gc::gc_field!(MapBody, jit_guard_flags),
            COLLECTION_JIT_FLAG_EXPANDO,
        )),
    }
}

/// Number of entries.
#[must_use]
pub fn map_len(map: JsMap, heap: &otter_gc::GcHeap) -> usize {
    let table = heap.read_payload(map, |body| body.table);
    read_table(heap, table, |body| body.live as usize)
}

/// `true` when empty.
#[must_use]
pub fn map_is_empty(map: JsMap, heap: &otter_gc::GcHeap) -> bool {
    map_len(map, heap) == 0
}

/// `Map.prototype.get` — Spec §24.1.3.6.
#[must_use]
pub fn map_get(map: JsMap, heap: &otter_gc::GcHeap, key: &Value) -> Option<Value> {
    let k = MapKey::from_value(key, heap);
    let table = heap.read_payload(map, |body| body.table);
    read_table(heap, table, |body| {
        find_entry(body, &k, heap).map(|idx| body.entries()[idx].values[0])
    })
}

/// `Map.prototype.has` — Spec §24.1.3.7.
#[must_use]
pub fn map_has(map: JsMap, heap: &otter_gc::GcHeap, key: &Value) -> bool {
    let k = MapKey::from_value(key, heap);
    let table = heap.read_payload(map, |body| body.table);
    read_table(heap, table, |body| find_entry(body, &k, heap).is_some())
}

/// `Map.prototype.set` — Spec §24.1.3.9. Updates in place
/// without changing insertion order; new keys append.
pub fn map_set(
    mut map: JsMap,
    heap: &mut otter_gc::GcHeap,
    key: Value,
    value: Value,
) -> Result<(), otter_gc::OutOfMemory> {
    map_set_with_roots(&mut map, heap, key, value, &mut |_| {})
}

/// Complete a Map write in its current storage. An overwrite keeps its
/// insertion position; an append takes the next position. A miss changes
/// nothing and needs a table reservation. No collection or JS can intervene.
#[must_use]
pub(crate) fn map_set_if_room(
    map: JsMap,
    heap: &mut otter_gc::GcHeap,
    key: Value,
    value: Value,
) -> bool {
    let table = heap.read_payload(map, |body| body.table);
    insert_if_room(heap, table, key, [value])
}

/// Only a full or absent table returns false. The probe and installation
/// share a noncollecting interval, including the original key projection.
fn insert_if_room<const N: usize>(
    heap: &mut otter_gc::GcHeap,
    table: table::TableHandle<OrderedEntry<N>>,
    key: Value,
    values: [Value; N],
) -> bool {
    if table.is_null() {
        return false;
    }
    let projected = MapKey::from_value(&key, heap);
    let (index, room) = heap.read_payload(table, |body| {
        (
            find_entry(body, &projected, heap),
            body.len() < body.capacity(),
        )
    });
    if let Some(index) = index {
        if N != 0 {
            heap.store_with(table, values.as_slice(), index, |body, values, index| {
                body.entries_mut()[index].values.copy_from_slice(values);
            });
        }
    } else if room {
        OrderedEntry::live(projected, key, values).append_to(heap, table);
    } else {
        return false;
    }
    true
}

/// `Map.prototype.set` for stack-visible VM construction paths.
pub(crate) fn map_set_with_roots(
    map: &mut JsMap,
    heap: &mut otter_gc::GcHeap,
    key: Value,
    value: Value,
    external_visit: &mut PendingRoots<'_>,
) -> Result<(), otter_gc::OutOfMemory> {
    let table = heap.read_payload(*map, |body| body.table);
    insert_entry(
        map,
        heap,
        table,
        key,
        [value],
        external_visit,
        otter_gc::gc_field!(MapBody, table),
    )
}

/// `Map.prototype.delete` — Spec §24.1.3.3. Returns `true` when
/// the entry existed.
pub fn map_delete(map: JsMap, heap: &mut otter_gc::GcHeap, key: &Value) -> bool {
    let k = MapKey::from_value(key, heap);
    let table = heap.read_payload(map, |body| body.table);
    delete_entry(heap, table, k)
}

/// `Map.prototype.clear` — Spec §24.1.3.2.
pub fn map_clear(map: JsMap, heap: &mut otter_gc::GcHeap) {
    let table = heap.read_payload(map, |body| body.table);
    if !table.is_null() {
        heap.edit_current(table, (), |body, ()| body.clear_entries());
    }
}

fn snapshot_keys<const N: usize>(
    heap: &otter_gc::GcHeap,
    table: table::TableHandle<OrderedEntry<N>>,
) -> Vec<Value> {
    read_table(heap, table, |body| {
        body.entries()
            .iter()
            .filter_map(|entry| entry.is_live().then_some(entry.key))
            .collect()
    })
}

/// Snapshot key list (in insertion order).
#[must_use]
pub fn map_keys(map: JsMap, heap: &otter_gc::GcHeap) -> Vec<Value> {
    let table = heap.read_payload(map, |body| body.table);
    snapshot_keys(heap, table)
}

/// Snapshot value list (in insertion order).
#[must_use]
pub fn map_values(map: JsMap, heap: &otter_gc::GcHeap) -> Vec<Value> {
    let table = heap.read_payload(map, |body| body.table);
    read_table(heap, table, |body| {
        body.entries()
            .iter()
            .filter_map(|entry| entry.is_live().then_some(entry.values[0]))
            .collect()
    })
}

/// Snapshot entry list.
#[must_use]
pub fn map_entries(map: JsMap, heap: &otter_gc::GcHeap) -> Vec<(Value, Value)> {
    let table = heap.read_payload(map, |body| body.table);
    read_table(heap, table, |body| {
        body.entries().iter().filter_map(MapEntry::pair).collect()
    })
}

/// Advance an insertion-order cursor past the next live Map entry.
pub(crate) fn map_next(
    map: JsMap,
    heap: &otter_gc::GcHeap,
    cursor: &mut usize,
) -> Option<(Value, Value)> {
    let table = heap.read_payload(map, |body| body.table);
    read_table(heap, table, |body| {
        body.next_live(cursor).and_then(MapEntry::pair)
    })
}

/// Identity comparison.
#[must_use]
pub fn map_ptr_eq(a: JsMap, b: JsMap) -> bool {
    a == b
}

/// JS `Set` — ordered unique-element store.
pub type JsSet = otter_gc::Gc<SetBody>;

#[derive(Debug, otter_macros::Pelt)]
#[pelt(tag = SET_BODY_TYPE_TAG, value_cell, image_scalars)]
#[repr(C)]
/// GC-allocated storage backing every [`JsSet`] handle.
pub struct SetBody {
    /// Map word: this value cell's type, at body offset 0.
    pub(crate) map: otter_gc::cell_map::TypeMap<SET_BODY_TYPE_TAG>,
    /// Same low bits as [`MapBody::jit_guard_flags`]. Bit 2 keeps host-owned
    /// immutable snapshots on the checked path for borrowed Set mutators.
    #[pelt(skip)]
    jit_guard_flags: u32,
    /// Insertion-ordered `[[SetData]]` and its collision chains, in one
    /// GC body. Deleted entries become tombstones so active iterators and
    /// `forEach` observe later additions before exhaustion. Null until
    /// the first insertion.
    table: table::TableHandle<SetEntry>,
    /// Lazy ordinary own-property bag (see [`MapBody::expando`]).
    expando: crate::object::JsObject,
    prototype_override: Value,
}

impl Default for SetBody {
    fn default() -> Self {
        Self {
            map: otter_gc::cell_map::TypeMap::NEW,
            jit_guard_flags: 0,
            table: otter_gc::Gc::null(),
            expando: crate::object::JsObject::null(),
            prototype_override: Value::hole(),
        }
    }
}

impl SetBody {
    fn readonly(&self) -> bool {
        self.jit_guard_flags & SET_JIT_FLAG_READONLY != 0
    }

    pub(crate) fn visit_function_ids(&self, visitor: &mut dyn FnMut(u32)) {
        crate::code_liveness::visit_value(&self.prototype_override, visitor);
    }
}

pub(crate) const SET_BODY_JIT_GUARD_FLAGS_OFFSET: usize =
    std::mem::offset_of!(SetBody, jit_guard_flags);

const _: () = assert!(SET_BODY_JIT_GUARD_FLAGS_OFFSET == MAP_BODY_JIT_GUARD_FLAGS_OFFSET);
const _: () = assert!(std::mem::offset_of!(SetBody, table) == MAP_BODY_TABLE_OFFSET);
const _: () = assert!(size_of::<MapBody>() == 24 && size_of::<SetBody>() == 24);

/// Allocate a fresh empty `Set`.
pub fn alloc_set(heap: &mut otter_gc::GcHeap) -> Result<JsSet, otter_gc::OutOfMemory> {
    heap.alloc_old(SetBody::default())
}

/// Allocate a fresh empty `Set` while exposing caller-owned roots.
pub(crate) fn alloc_set_with_roots(
    heap: &mut otter_gc::GcHeap,
    external_visit: &mut PendingRoots<'_>,
) -> Result<JsSet, otter_gc::OutOfMemory> {
    heap.alloc_with_roots(SetBody::default(), external_visit)
}

pub(crate) fn set_prototype_override(set: JsSet, heap: &otter_gc::GcHeap) -> Option<Value> {
    heap.read_payload(set, |body| {
        (!body.prototype_override.is_hole()).then_some(body.prototype_override)
    })
}

/// Ordinary own-property bag for a Set, if materialized.
pub(crate) fn set_expando(set: JsSet, heap: &otter_gc::GcHeap) -> Option<crate::object::JsObject> {
    heap.read_payload(set, |body| {
        (!body.expando.is_null()).then_some(body.expando)
    })
}

pub(crate) fn set_expando_fields() -> crate::property_dispatch::ExpandoFields<SetBody> {
    crate::property_dispatch::ExpandoFields {
        bag: otter_gc::gc_field!(SetBody, expando),
        guard: Some((
            otter_gc::gc_field!(SetBody, jit_guard_flags),
            COLLECTION_JIT_FLAG_EXPANDO,
        )),
    }
}

pub(crate) fn set_set_prototype_override(
    set: JsSet,
    heap: &mut otter_gc::GcHeap,
    proto: Option<Value>,
) {
    heap.store_with(
        set,
        proto.unwrap_or_else(Value::hole),
        (),
        |body, proto, ()| {
            update_prototype_guard(&mut body.jit_guard_flags, proto);
            body.prototype_override = proto;
        },
    );
}

/// Number of unique entries.
#[must_use]
pub fn set_len(set: JsSet, heap: &otter_gc::GcHeap) -> usize {
    let table = heap.read_payload(set, |body| body.table);
    read_table(heap, table, |body| body.live as usize)
}

/// `true` when empty.
#[must_use]
pub fn set_is_empty(set: JsSet, heap: &otter_gc::GcHeap) -> bool {
    set_len(set, heap) == 0
}

/// `Set.prototype.has` — Spec §24.2.3.7.
#[must_use]
pub fn set_has(set: JsSet, heap: &otter_gc::GcHeap, value: &Value) -> bool {
    let k = MapKey::from_value(value, heap);
    let table = heap.read_payload(set, |body| body.table);
    read_table(heap, table, |body| find_entry(body, &k, heap).is_some())
}

/// `Set.prototype.add` — Spec §24.2.3.1.
pub fn set_add(
    mut set: JsSet,
    heap: &mut otter_gc::GcHeap,
    value: Value,
) -> Result<(), otter_gc::OutOfMemory> {
    set_add_with_roots(&mut set, heap, value, &mut |_| {})
}

/// Keep the insertion position on a duplicate. Decline a full or absent
/// table before writes, and preserve the ordinary read-only no-op.
pub(crate) fn set_add_if_room(set: JsSet, heap: &mut otter_gc::GcHeap, key: Value) -> bool {
    let Some(table) = writable_set_table(set, heap) else {
        return true;
    };
    insert_if_room(heap, table, key, [])
}

/// `Set.prototype.add` for stack-visible VM construction paths.
pub(crate) fn set_add_with_roots(
    set: &mut JsSet,
    heap: &mut otter_gc::GcHeap,
    value: Value,
    external_visit: &mut PendingRoots<'_>,
) -> Result<(), otter_gc::OutOfMemory> {
    let Some(table) = writable_set_table(*set, heap) else {
        return Ok(());
    };
    insert_entry(
        set,
        heap,
        table,
        value,
        [],
        external_visit,
        otter_gc::gc_field!(SetBody, table),
    )
}

/// A read-only Set declines all entry changes before any projection.
fn writable_set_table(set: JsSet, heap: &otter_gc::GcHeap) -> Option<table::TableHandle<SetEntry>> {
    heap.read_payload(set, |body| (!body.readonly()).then_some(body.table))
}

/// `Set.prototype.delete` — Spec §24.2.3.4.
pub fn set_delete(set: JsSet, heap: &mut otter_gc::GcHeap, value: &Value) -> bool {
    let Some(table) = writable_set_table(set, heap) else {
        return false;
    };
    let k = MapKey::from_value(value, heap);
    delete_entry(heap, table, k)
}

/// `Set.prototype.clear` — Spec §24.2.3.3.
pub fn set_clear(set: JsSet, heap: &mut otter_gc::GcHeap) {
    if let Some(table) = writable_set_table(set, heap)
        && !table.is_null()
    {
        heap.edit_current(table, (), |body, ()| body.clear_entries());
    }
}

/// Whether host code has sealed this Set's internal entry snapshot.
#[must_use]
pub fn set_is_readonly(set: JsSet, heap: &otter_gc::GcHeap) -> bool {
    heap.read_payload(set, SetBody::readonly)
}

/// Seal a host-owned Set snapshot and freeze its ordinary expando properties.
/// ECMAScript `Object.freeze(new Set())` does not call this: normal Sets remain
/// free to mutate their internal `[[SetData]]` after ordinary property freeze.
pub fn set_make_readonly(
    set: JsSet,
    heap: &mut otter_gc::GcHeap,
) -> Result<(), otter_gc::OutOfMemory> {
    let roots = otter_gc::HandleScope::new(heap.handle_stack());
    let owner = roots.local(set, heap);
    let mut expando = owner.read(heap, |body| body.expando);
    if !expando.is_null() {
        crate::object::freeze(&mut expando, heap)?;
    }
    owner.update(
        heap,
        otter_gc::gc_field!(SetBody, jit_guard_flags),
        |flags| {
            *flags |= SET_JIT_FLAG_READONLY;
        },
    );
    Ok(())
}

/// Snapshot value list in insertion order.
#[must_use]
pub fn set_values(set: JsSet, heap: &otter_gc::GcHeap) -> Vec<Value> {
    let table = heap.read_payload(set, |body| body.table);
    snapshot_keys(heap, table)
}

/// Advance an insertion-order cursor past the next live Set entry.
pub(crate) fn set_next(set: JsSet, heap: &otter_gc::GcHeap, cursor: &mut usize) -> Option<Value> {
    let table = heap.read_payload(set, |body| body.table);
    read_table(heap, table, |body| {
        body.next_live(cursor).map(|entry| entry.key)
    })
}

/// Identity comparison.
#[must_use]
pub fn set_ptr_eq(a: JsSet, b: JsSet) -> bool {
    a == b
}

/// JS `WeakMap` — weakly-held object / unregistered-symbol-key table.
pub type JsWeakMap = otter_gc::Gc<WeakMapBody>;

/// A validated object or nonregistered symbol. The table compares their
/// compressed cell identities and preserves the full tagged key for relocation.
#[derive(Clone, Copy)]
struct WeakCollectionKey(Value);

#[derive(otter_macros::Pelt)]
#[pelt(tag = WEAK_MAP_BODY_TYPE_TAG, value_cell, image_scalars, ephemeron_via = crate::heap_read::walk_weak_map)]
/// GC-allocated storage backing every [`JsWeakMap`] handle.
///
/// The entries live in a [`weak_table::WeakTableBody`] this body names
/// by handle. The handle is a strong edge — the table cell must live as
/// long as the map — but the table's own strong trace is empty:
/// ephemeron entries are not ordinary edges, and the `ephemeron_via`
/// hook reaches them through the handle so the fixpoint marks a value
/// only after its key is already live.
#[repr(C)]
pub struct WeakMapBody {
    /// Map word: this value cell's type, at body offset 0.
    pub(crate) map: otter_gc::cell_map::TypeMap<WEAK_MAP_BODY_TYPE_TAG>,
    table: weak_table::WeakTableHandle<weak_table::MapKind>,
    prototype_override: Value,
    /// Lazy ordinary own-property bag (see [`MapBody::expando`]).
    expando: crate::object::JsObject,
}

impl Default for WeakMapBody {
    fn default() -> Self {
        Self {
            map: otter_gc::cell_map::TypeMap::NEW,
            table: otter_gc::Gc::null(),
            expando: crate::object::JsObject::null(),
            prototype_override: Value::hole(),
        }
    }
}

impl WeakMapBody {
    pub(crate) const TABLE: otter_gc::raw::TableUnits<
        Self,
        weak_table::WeakTableBody<weak_table::MapKind>,
        u32,
    > = otter_gc::raw::TableUnits::new(
        |owner: &Self| &owner.table,
        weak_table::WeakTableBody::unit_count,
    );

    pub(crate) fn visit_function_ids(&self, visitor: &mut dyn FnMut(u32)) {
        crate::code_liveness::visit_value(&self.prototype_override, visitor);
    }
}

pub(crate) fn weak_map_expando(
    map: JsWeakMap,
    heap: &otter_gc::GcHeap,
) -> Option<crate::object::JsObject> {
    heap.read_payload(map, |body| {
        (!body.expando.is_null()).then_some(body.expando)
    })
}

pub(crate) fn weak_map_expando_fields() -> crate::property_dispatch::ExpandoFields<WeakMapBody> {
    crate::property_dispatch::ExpandoFields {
        bag: otter_gc::gc_field!(WeakMapBody, expando),
        guard: None,
    }
}

pub(crate) fn weak_set_expando(
    set: JsWeakSet,
    heap: &otter_gc::GcHeap,
) -> Option<crate::object::JsObject> {
    heap.read_payload(set, |body| {
        (!body.expando.is_null()).then_some(body.expando)
    })
}

pub(crate) fn weak_set_expando_fields() -> crate::property_dispatch::ExpandoFields<WeakSetBody> {
    crate::property_dispatch::ExpandoFields {
        bag: otter_gc::gc_field!(WeakSetBody, expando),
        guard: None,
    }
}

/// Allocate a fresh empty `WeakMap`.
pub fn alloc_weak_map(heap: &mut otter_gc::GcHeap) -> Result<JsWeakMap, otter_gc::OutOfMemory> {
    heap.alloc_old(WeakMapBody::default())
}

/// Allocate a fresh empty `WeakMap` while exposing caller-owned roots.
pub(crate) fn alloc_weak_map_with_roots(
    heap: &mut otter_gc::GcHeap,
    external_visit: &mut PendingRoots<'_>,
) -> Result<JsWeakMap, otter_gc::OutOfMemory> {
    heap.alloc_with_roots(WeakMapBody::default(), external_visit)
}

pub(crate) fn weak_map_prototype_override(
    map: JsWeakMap,
    heap: &otter_gc::GcHeap,
) -> Option<Value> {
    heap.read_payload(map, |body| {
        (!body.prototype_override.is_hole()).then_some(body.prototype_override)
    })
}

pub(crate) fn set_weak_map_prototype_override(
    map: JsWeakMap,
    heap: &mut otter_gc::GcHeap,
    proto: Option<Value>,
) {
    heap.store_field(map, proto.unwrap_or_else(Value::hole), |body| {
        &mut body.prototype_override
    });
}

/// `WeakMap.prototype.get` — Spec §24.3.3.3.
pub fn weak_map_get(
    map: JsWeakMap,
    heap: &mut otter_gc::GcHeap,
    key: &Value,
) -> Result<Option<Value>, CollectionError> {
    let key = weak_collection_key(key, heap)?;
    let table = heap.read_payload(map, |body| body.table);
    Ok(weak_table::lookup(heap, table, &key).map(|(_, value)| value))
}

/// `WeakMap.prototype.has` — Spec §24.3.3.4.
pub fn weak_map_has(
    map: JsWeakMap,
    heap: &mut otter_gc::GcHeap,
    key: &Value,
) -> Result<bool, CollectionError> {
    let key = weak_collection_key(key, heap)?;
    let table = heap.read_payload(map, |body| body.table);
    Ok(weak_table::lookup(heap, table, &key).is_some())
}

fn weak_table_len<K: weak_table::WeakTableKind>(
    heap: &otter_gc::GcHeap,
    table: weak_table::WeakTableHandle<K>,
) -> usize {
    if table.is_null() {
        return 0;
    }
    heap.read_payload(table, weak_table::WeakTableBody::len)
}

/// Number of weak-map entries currently stored.
#[must_use]
pub fn weak_map_len(map: JsWeakMap, heap: &otter_gc::GcHeap) -> usize {
    let table = heap.read_payload(map, |body| body.table);
    weak_table_len(heap, table)
}

/// `WeakMap.prototype.set` — Spec §24.3.3.5.
pub fn weak_map_set(
    mut map: JsWeakMap,
    heap: &mut otter_gc::GcHeap,
    key: Value,
    value: Value,
) -> Result<(), CollectionError> {
    weak_map_set_with_roots(&mut map, heap, key, value, &mut |_| {})
}

/// `WeakMap.prototype.set` for stack/native-visible VM construction paths.
pub(crate) fn weak_map_set_with_roots(
    map: &mut JsWeakMap,
    heap: &mut otter_gc::GcHeap,
    mut key: Value,
    mut value: Value,
    external_visit: &mut PendingRoots<'_>,
) -> Result<(), CollectionError> {
    let lookup = weak_collection_key(&key, heap)?;
    let previous = heap.read_payload(*map, |body| body.table);
    if let Some((index, _)) = weak_table::lookup(heap, previous, &lookup) {
        weak_table::replace(heap, previous, index, value);
        return Ok(());
    }
    let table = reserve_weak_entry(
        map,
        heap,
        previous,
        &mut |visitor| {
            external_visit(visitor);
            key.trace_body(visitor);
            value.trace_body(visitor);
        },
        otter_gc::gc_field!(WeakMapBody, table),
    )?;
    // A collection may prune entries but cannot insert the missing key.
    let key = weak_collection_key(&key, heap)?;
    weak_table::insert(heap, table, key, value);
    Ok(())
}

/// `WeakMap.prototype.delete` — Spec §24.3.3.2.
pub fn weak_map_delete(
    map: JsWeakMap,
    heap: &mut otter_gc::GcHeap,
    key: &Value,
) -> Result<bool, CollectionError> {
    let key = weak_collection_key(key, heap)?;
    let table = heap.read_payload(map, |body| body.table);
    Ok(weak_table::delete(heap, table, &key))
}

/// JS `WeakSet` — weakly-held object / unregistered-symbol set.
pub type JsWeakSet = otter_gc::Gc<WeakSetBody>;

#[derive(otter_macros::Pelt)]
#[pelt(tag = WEAK_SET_BODY_TYPE_TAG, value_cell, image_scalars, ephemeron_via = crate::heap_read::walk_weak_set)]
/// GC-allocated storage backing every [`JsWeakSet`] handle.
///
/// The entries live in a [`weak_table::WeakTableBody`] this body names
/// by handle. A set row omits the map's conditional value words.
#[repr(C)]
pub struct WeakSetBody {
    /// Map word: this value cell's type, at body offset 0.
    pub(crate) map: otter_gc::cell_map::TypeMap<WEAK_SET_BODY_TYPE_TAG>,
    table: weak_table::WeakTableHandle<weak_table::SetKind>,
    prototype_override: Value,
    /// Lazy ordinary own-property bag (see [`MapBody::expando`]).
    expando: crate::object::JsObject,
}

impl Default for WeakSetBody {
    fn default() -> Self {
        Self {
            map: otter_gc::cell_map::TypeMap::NEW,
            table: otter_gc::Gc::null(),
            expando: crate::object::JsObject::null(),
            prototype_override: Value::hole(),
        }
    }
}

impl WeakSetBody {
    pub(crate) const TABLE: otter_gc::raw::TableUnits<
        Self,
        weak_table::WeakTableBody<weak_table::SetKind>,
        u32,
    > = otter_gc::raw::TableUnits::new(
        |owner: &Self| &owner.table,
        weak_table::WeakTableBody::unit_count,
    );

    pub(crate) fn visit_function_ids(&self, visitor: &mut dyn FnMut(u32)) {
        crate::code_liveness::visit_value(&self.prototype_override, visitor);
    }
}

/// Allocate a fresh empty `WeakSet`.
pub fn alloc_weak_set(heap: &mut otter_gc::GcHeap) -> Result<JsWeakSet, otter_gc::OutOfMemory> {
    heap.alloc_old(WeakSetBody::default())
}

/// Allocate a fresh empty `WeakSet` while exposing caller-owned roots.
pub(crate) fn alloc_weak_set_with_roots(
    heap: &mut otter_gc::GcHeap,
    external_visit: &mut PendingRoots<'_>,
) -> Result<JsWeakSet, otter_gc::OutOfMemory> {
    heap.alloc_with_roots(WeakSetBody::default(), external_visit)
}

pub(crate) fn weak_set_prototype_override(
    set: JsWeakSet,
    heap: &otter_gc::GcHeap,
) -> Option<Value> {
    heap.read_payload(set, |body| {
        (!body.prototype_override.is_hole()).then_some(body.prototype_override)
    })
}

pub(crate) fn set_weak_set_prototype_override(
    set: JsWeakSet,
    heap: &mut otter_gc::GcHeap,
    proto: Option<Value>,
) {
    heap.store_field(set, proto.unwrap_or_else(Value::hole), |body| {
        &mut body.prototype_override
    });
}

/// `WeakSet.prototype.has` — Spec §24.4.3.4.
pub fn weak_set_has(
    set: JsWeakSet,
    heap: &mut otter_gc::GcHeap,
    value: &Value,
) -> Result<bool, CollectionError> {
    let key = weak_collection_key(value, heap)?;
    let table = heap.read_payload(set, |body| body.table);
    Ok(weak_table::lookup(heap, table, &key).is_some())
}

/// Number of weak-set entries currently stored.
#[must_use]
pub fn weak_set_len(set: JsWeakSet, heap: &otter_gc::GcHeap) -> usize {
    let table = heap.read_payload(set, |body| body.table);
    weak_table_len(heap, table)
}

/// `WeakSet.prototype.add` — Spec §24.4.3.1.
pub fn weak_set_add(
    mut set: JsWeakSet,
    heap: &mut otter_gc::GcHeap,
    value: Value,
) -> Result<(), CollectionError> {
    weak_set_add_with_roots(&mut set, heap, value, &mut |_| {})
}

/// `WeakSet.prototype.add` for stack/native-visible VM construction paths.
pub(crate) fn weak_set_add_with_roots(
    set: &mut JsWeakSet,
    heap: &mut otter_gc::GcHeap,
    mut value: Value,
    external_visit: &mut PendingRoots<'_>,
) -> Result<(), CollectionError> {
    let key = weak_collection_key(&value, heap)?;
    let previous = heap.read_payload(*set, |body| body.table);
    if weak_table::lookup(heap, previous, &key).is_some() {
        return Ok(());
    }
    let table = reserve_weak_entry(
        set,
        heap,
        previous,
        &mut |visitor| {
            external_visit(visitor);
            value.trace_body(visitor);
        },
        otter_gc::gc_field!(WeakSetBody, table),
    )?;
    let key = weak_collection_key(&value, heap)?;
    weak_table::insert(heap, table, key, Value::undefined());
    Ok(())
}

/// `WeakSet.prototype.delete` — Spec §24.4.3.3.
pub fn weak_set_delete(
    set: JsWeakSet,
    heap: &mut otter_gc::GcHeap,
    value: &Value,
) -> Result<bool, CollectionError> {
    let key = weak_collection_key(value, heap)?;
    let table = heap.read_payload(set, |body| body.table);
    Ok(weak_table::delete(heap, table, &key))
}

fn prune_table<K: weak_table::WeakTableKind>(
    heap: &mut otter_gc::GcHeap,
    table: weak_table::WeakTableHandle<K>,
) {
    if !table.is_null() {
        crate::heap_read::prune_weak_table(heap, table);
    }
}

/// Run the WeakMap / WeakSet ephemeron fixpoint after ordinary mark.
pub fn run_ephemeron_fixpoint(heap: &mut otter_gc::GcHeap) {
    use otter_gc::GcStore;
    if heap.ephemeron_table_count() == 0 {
        return;
    }
    let mut additions = Vec::new();
    loop {
        additions.clear();
        for index in 0..heap.ephemeron_table_count() {
            let Some(map) = heap.marked_ephemeron::<WeakMapBody>(index) else {
                continue;
            };
            let table = map.read(|body| body.table);
            weak_table::for_each(heap, table, |key, value| {
                if heap.is_marked(key) {
                    value.visit_gc_edges(&mut |edge| additions.push(edge));
                }
            });
        }
        if !heap.mark_additional(&additions) {
            break;
        }
    }

    // A stopped prune cannot grow or reorder the registry. Reload the
    // current entry before taking the table's exclusive payload borrow.
    for index in 0..heap.ephemeron_table_count() {
        if let Some(map) = heap.marked_ephemeron::<WeakMapBody>(index) {
            prune_table(heap, map.read(|body| body.table));
        } else if let Some(set) = heap.marked_ephemeron::<WeakSetBody>(index) {
            prune_table(heap, set.read(|body| body.table));
        }
    }
}

/// Project a value accepted by `CanBeHeldWeakly` to a weak collection key.
fn weak_collection_key(
    value: &Value,
    heap: &otter_gc::GcHeap,
) -> Result<WeakCollectionKey, CollectionError> {
    // §6.1.7.4 CanBeHeldWeakly — check Symbol first: a Symbol is also
    // GC-backed (as_raw_gc would match it), but a registered
    // (Symbol.for) symbol cannot be held weakly and must be rejected.
    if let Some(symbol) = value.as_symbol(heap) {
        if symbol.is_registered() {
            return Err(CollectionError::NonObjectKey);
        }
        return Ok(WeakCollectionKey(*value));
    }
    // Only genuine Objects can be held weakly. `as_raw_gc` also matches
    // GC-backed primitives (String / BigInt), so gate on the positive
    // object-type predicate first.
    if value.is_object_type() && value.as_raw_gc().is_some() {
        return Ok(WeakCollectionKey(*value));
    }
    Err(CollectionError::NonObjectKey)
}

impl crate::pelt::PeltField for MapKey {
    fn pelt_trace(&mut self, visitor: &mut BodyTracer<'_>) {
        match self {
            // The object key holds a live `Value` slot the collector rewrites.
            MapKey::ObjectValue(value) => value.trace_body(visitor),
            // A string key's body handle moves under a young-gen scavenge, so
            // its slot must be traced too (the equality path reads the body).
            MapKey::String(s, _) => s.trace_handle_slot(visitor),
            MapKey::BigInt(b, _) => b.trace_handle_slot(visitor),
            MapKey::Undefined
            | MapKey::Null
            | MapKey::Boolean(_)
            | MapKey::Number(_)
            | MapKey::Symbol(_) => {}
        }
    }
}

/// Grow a collection with its owner rooted through allocation, including
/// the failure path. The fresh table is fully initialized before publication.
fn replace_table<T: otter_gc::SafeTraceable, U: otter_gc::SafeTraceable>(
    owner: &mut otter_gc::Gc<T>,
    heap: &mut otter_gc::GcHeap,
    previous: otter_gc::Gc<U>,
    allocate: impl FnOnce(
        &mut otter_gc::GcHeap,
        Option<&otter_gc::Local<'_, U>>,
    ) -> Result<otter_gc::Gc<U>, otter_gc::OutOfMemory>,
    slot: otter_gc::GcField<T, otter_gc::Gc<U>>,
) -> Result<otter_gc::Gc<U>, otter_gc::OutOfMemory> {
    let scope = otter_gc::HandleScope::new(heap.handle_stack());
    let root = scope.local(*owner, heap);
    let source = (!previous.is_null()).then(|| scope.local(previous, heap));
    let result = allocate(heap, source.as_ref());
    root.store_into(heap, owner);
    let table = result?;
    let table_root = scope.local(table, heap);
    root.store_field(heap, &table_root, slot);
    Ok(table)
}

/// Reclaim deleted entries before growing. Only the original values are
/// roots during reservation, so no pre-GC key projection can reach the store.
fn insert_entry<T: otter_gc::SafeTraceable, const N: usize>(
    owner: &mut otter_gc::Gc<T>,
    heap: &mut otter_gc::GcHeap,
    previous: table::TableHandle<OrderedEntry<N>>,
    mut key: Value,
    mut values: [Value; N],
    external_visit: &mut PendingRoots<'_>,
    slot: otter_gc::GcField<T, table::TableHandle<OrderedEntry<N>>>,
) -> Result<(), otter_gc::OutOfMemory> {
    if insert_if_room(heap, previous, key, values) {
        return Ok(());
    }
    let table = if let Some(reservation) = table::reservation_for(heap, previous) {
        replace_table(
            owner,
            heap,
            previous,
            |heap, previous| {
                table::alloc_table(heap, previous, reservation, &mut |visitor| {
                    external_visit(visitor);
                    key.trace_body(visitor);
                    for value in &mut values {
                        value.trace_body(visitor);
                    }
                })
            },
            slot,
        )?
    } else {
        previous
    };
    let projected = MapKey::from_value(&key, heap);
    OrderedEntry::live(projected, key, values).append_to(heap, table);
    Ok(())
}

/// The weak table's entries are ephemerons. Only the table handle is
/// published through the owner's strong write barrier.
fn reserve_weak_entry<T: otter_gc::SafeTraceable, K: weak_table::WeakTableKind>(
    owner: &mut otter_gc::Gc<T>,
    heap: &mut otter_gc::GcHeap,
    previous: weak_table::WeakTableHandle<K>,
    external_visit: &mut PendingRoots<'_>,
    slot: otter_gc::GcField<T, weak_table::WeakTableHandle<K>>,
) -> Result<weak_table::WeakTableHandle<K>, otter_gc::OutOfMemory> {
    let capacity = if previous.is_null() {
        4
    } else {
        let (len, capacity) = heap.read_payload(previous, |table| (table.len(), table.capacity()));
        if len < capacity {
            return Ok(previous);
        }
        capacity.saturating_mul(2)
    };
    replace_table(
        owner,
        heap,
        previous,
        |heap, previous| weak_table::grow(heap, previous, capacity, external_visit),
        slot,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::number::NumberValue;
    use otter_gc::{GcHeap, HandleScope};

    fn string_key<'a>(
        roots: &'a HandleScope,
        heap: &mut GcHeap,
        text: &str,
    ) -> impl Fn(&GcHeap) -> Value + 'a {
        let key = roots.local(JsString::from_str(text, heap).unwrap().handle(), heap);
        move |heap| Value::string(JsString::from_handle(key.for_store(heap), heap))
    }

    fn n(i: i32) -> Value {
        Value::number(NumberValue::from_i32(i))
    }

    fn young_object_value(heap: &mut otter_gc::GcHeap) -> Value {
        let mut no_roots = |_visitor: &mut otter_gc::BodyTracer<'_>| {};
        Value::object(crate::object::alloc_fixture_object_with_roots(heap, &mut no_roots).unwrap())
    }

    #[test]
    fn image_keeps_explicit_null_and_undefined_collection_prototypes() {
        use otter_gc::SafeTraceable;
        let mut heap = GcHeap::new().unwrap();
        let map = alloc_map(&mut heap).unwrap();
        assert!(map_expando(map, &heap).is_none());
        assert!(map_prototype_override(map, &heap).is_none());
        for proto in [Some(Value::null()), Some(Value::undefined()), None] {
            set_map_prototype_override(map, &mut heap, proto);
            assert_eq!(map_prototype_override(map, &heap), proto);
            heap.read_resident(map, |body| {
                let mut image = [0; size_of::<MapBody>()];
                MapBody::IMAGE_WRITER.unwrap()(body, &mut image);
                let start = std::mem::offset_of!(MapBody, prototype_override);
                assert_eq!(
                    image[start..start + 8],
                    proto.unwrap_or_else(Value::hole).to_bits().to_ne_bytes()
                );
                assert_eq!(body.jit_guard_flags != 0, proto.is_some());
            });
        }
    }

    #[test]
    fn expando_install_follows_receiver_and_invalidates_direct_hits() {
        let mut heap = crate::object::fixture_heap();
        let scope = HandleScope::new(heap.handle_stack());
        let map = heap.alloc(MapBody::default()).unwrap();
        let root = scope.local(map, &heap);
        heap.set_gc_stress(1, false);
        let bag = crate::property_dispatch::map_ensure_expando_pub(&mut heap, map).unwrap();
        assert_eq!(root.read(&heap, |body| body.expando), bag);
        assert_ne!(
            root.read(&heap, |body| body.jit_guard_flags) & COLLECTION_JIT_FLAG_EXPANDO,
            0
        );
        heap.collect_full(&mut |_| {}).unwrap();
        let current = root.read(&heap, |body| body.expando);
        assert_eq!(
            heap.debug_header_tag(current),
            Some(crate::object::OBJECT_BODY_TYPE_TAG)
        );
        let owner = root.for_store(&heap);
        assert_eq!(
            crate::property_dispatch::map_ensure_expando_pub(&mut heap, owner).unwrap(),
            current
        );
    }

    #[test]
    fn small_integral_map_keys_do_not_collapse_into_one_bucket() {
        let occupied = (0..64)
            .map(|value| {
                map_key_hash(&MapKey::Number(f64::from(value))).expect("number keys are indexed")
                    & 63
            })
            .collect::<std::collections::BTreeSet<_>>();

        assert!(
            occupied.len() >= 32,
            "64 adjacent integral keys occupied only {} buckets",
            occupied.len()
        );
    }

    #[test]
    fn map_entries_keep_the_compact_generated_layout() {
        assert_eq!(std::mem::size_of::<MapEntry>(), 32);
        assert_eq!(std::mem::size_of::<SetEntry>(), 24);
        assert_eq!(MAP_ENTRY_KEY_OFFSET, 0);
        assert_eq!(MAP_ENTRY_VALUE_OFFSET, 8);
        assert_eq!(MAP_ENTRY_NEXT_OFFSET, 24);
        assert_eq!(MAP_ENTRY_FLAGS_OFFSET, 28);
    }

    #[test]
    fn map_insertion_order_preserved() {
        let mut heap = otter_gc::GcHeap::new().expect("gc heap");
        let m = alloc_map(&mut heap).unwrap();
        map_set(m, &mut heap, n(1), Value::boolean(true)).unwrap();
        map_set(m, &mut heap, n(2), Value::boolean(false)).unwrap();
        map_set(m, &mut heap, n(1), Value::boolean(false)).unwrap(); // update
        let keys = map_keys(m, &heap);
        assert_eq!(keys.len(), 2);
        assert_eq!(keys[0].as_number().unwrap().as_smi(), Some(1));
        assert_eq!(keys[1].as_number().unwrap().as_smi(), Some(2));
        assert_eq!(map_get(m, &heap, &n(1)), Some(Value::boolean(false)));
    }

    #[test]
    fn map_string_keys_compare_by_content() {
        let mut heap = GcHeap::new().unwrap();
        let roots = HandleScope::new(heap.handle_stack());
        let map = roots.alloc_old(&mut heap, MapBody::default()).unwrap();
        let a = string_key(&roots, &mut heap, "hello");
        let b = string_key(&roots, &mut heap, "hello");
        assert_ne!(a(&heap).as_raw_gc(), b(&heap).as_raw_gc());

        let key = a(&heap);
        map_set(map.for_store(&heap), &mut heap, key, n(1)).unwrap();
        assert!(map_has(map.for_store(&heap), &heap, &b(&heap)));
        assert_eq!(map_get(map.for_store(&heap), &heap, &b(&heap)), Some(n(1)));

        // Equal content updates the existing slot despite distinct allocations.
        let key = b(&heap);
        map_set(map.for_store(&heap), &mut heap, key, n(2)).unwrap();
        assert_eq!(map_len(map.for_store(&heap), &heap), 1);
        assert_eq!(map_get(map.for_store(&heap), &heap, &a(&heap)), Some(n(2)));

        let other = string_key(&roots, &mut heap, "world");
        assert!(!map_has(map.for_store(&heap), &heap, &other(&heap)));
    }

    #[test]
    fn set_string_keys_compare_by_content() {
        let mut heap = GcHeap::new().unwrap();
        let roots = HandleScope::new(heap.handle_stack());
        let set = roots.alloc_old(&mut heap, SetBody::default()).unwrap();
        let a = string_key(&roots, &mut heap, "k");
        let b = string_key(&roots, &mut heap, "k");
        let key = a(&heap);
        set_add(set.for_store(&heap), &mut heap, key).unwrap();
        let key = b(&heap);
        set_add(set.for_store(&heap), &mut heap, key).unwrap();
        assert_eq!(set_len(set.for_store(&heap), &heap), 1);
        assert!(set_has(set.for_store(&heap), &heap, &b(&heap)));
    }

    #[test]
    fn map_reinsertion_keeps_storage_bounded() {
        let mut heap = GcHeap::new().unwrap();
        let roots = HandleScope::new(heap.handle_stack());
        let map = roots.alloc_old(&mut heap, MapBody::default()).unwrap();
        for key in 0..12 {
            map_set(map.for_store(&heap), &mut heap, n(key), n(key)).unwrap();
        }
        for i in 0..512 {
            let key = n(1 + i % 11);
            assert!(map_delete(map.for_store(&heap), &mut heap, &key));
            map_set(map.for_store(&heap), &mut heap, key, n(i)).unwrap();
        }
        let table = map.read(&heap, |body| body.table);
        assert_eq!(heap.read_payload(table, |body| body.capacity()), 16);
        assert_eq!(map_len(map.for_store(&heap), &heap), 12);
        assert_eq!(map_keys(map.for_store(&heap), &heap)[0], n(0));
    }

    #[test]
    fn map_samevaluezero_zero_collapse() {
        let mut heap = otter_gc::GcHeap::new().expect("gc heap");
        let m = alloc_map(&mut heap).unwrap();
        map_set(
            m,
            &mut heap,
            Value::number(NumberValue::from_f64(-0.0)),
            n(7),
        )
        .unwrap();
        let v = map_get(m, &heap, &Value::number(NumberValue::from_f64(0.0)));
        assert_eq!(v, Some(n(7)));
    }

    #[test]
    fn map_samevaluezero_nan_matches() {
        let mut heap = otter_gc::GcHeap::new().expect("gc heap");
        let m = alloc_map(&mut heap).unwrap();
        map_set(
            m,
            &mut heap,
            Value::number(NumberValue::from_f64(f64::NAN)),
            n(9),
        )
        .unwrap();
        let v = map_get(m, &heap, &Value::number(NumberValue::from_f64(f64::NAN)));
        assert_eq!(v, Some(n(9)));
    }

    #[test]
    fn set_dedupes() {
        let mut heap = otter_gc::GcHeap::new().expect("gc heap");
        let s = alloc_set(&mut heap).unwrap();
        set_add(s, &mut heap, n(1)).unwrap();
        set_add(s, &mut heap, n(1)).unwrap();
        set_add(s, &mut heap, n(2)).unwrap();
        assert_eq!(set_len(s, &heap), 2);
    }

    #[test]
    fn readonly_set_ignores_every_mutator() {
        let mut heap = otter_gc::GcHeap::new().expect("gc heap");
        let s = alloc_set(&mut heap).unwrap();
        set_add(s, &mut heap, n(1)).unwrap();
        set_make_readonly(s, &mut heap).expect("readonly Set snapshot");
        set_set_prototype_override(s, &mut heap, Some(Value::null()));
        set_set_prototype_override(s, &mut heap, None);
        set_add(s, &mut heap, n(2)).unwrap();
        assert!(!set_delete(s, &mut heap, &n(1)));
        set_clear(s, &mut heap);
        assert!(set_is_readonly(s, &heap));
        assert_eq!(set_values(s, &heap), vec![n(1)]);
    }

    #[test]
    fn grown_tables_trace_copied_entries_and_rehash_moved_keys() {
        let mut heap = GcHeap::new().unwrap();
        // Force the first relocation after both replacement tables are full.
        heap.set_gc_stress(0, false);
        let roots = HandleScope::new(heap.handle_stack());
        let map = roots.alloc_old(&mut heap, MapBody::default()).unwrap();
        let set = roots.alloc_old(&mut heap, SetBody::default()).unwrap();
        let key = roots.local(
            crate::object::alloc_fixture_object_with_roots(&mut heap, &mut |_| {}).unwrap(),
            &heap,
        );
        let value = young_object_value(&mut heap);
        let before = Value::from_local(&heap, &key);
        map_set(map.for_store(&heap), &mut heap, before, value).unwrap();
        set_add(set.for_store(&heap), &mut heap, before).unwrap();
        for i in 1..8 {
            map_set(map.for_store(&heap), &mut heap, n(i), n(i)).unwrap();
            set_add(set.for_store(&heap), &mut heap, n(i)).unwrap();
        }
        heap.collect_minor(otter_gc::EmptyRoots).unwrap();
        let current = Value::from_local(&heap, &key);
        assert_ne!(current.as_raw_gc(), before.as_raw_gc());
        let map = map.for_store(&heap);
        let set = set.for_store(&heap);
        assert!(map_has(map, &heap, &current));
        let moved = map_get(map, &heap, &current).unwrap();
        assert_ne!(moved.as_raw_gc().unwrap(), value.as_raw_gc().unwrap());
        assert!(set_has(set, &heap, &current));
        assert_eq!(map_keys(map, &heap)[0], current);
        assert_eq!(set_values(set, &heap)[0], current);
    }

    #[test]
    fn weakmap_rejects_primitive_keys() {
        let mut heap = otter_gc::GcHeap::new().expect("gc heap");
        let wm = alloc_weak_map(&mut heap).unwrap();
        let err = weak_map_set(wm, &mut heap, n(1), Value::boolean(true)).unwrap_err();
        assert!(matches!(err, CollectionError::NonObjectKey));
    }

    #[test]
    fn weakmap_object_key_roundtrips() {
        let mut heap = otter_gc::GcHeap::new().expect("gc heap");
        let wm = alloc_weak_map(&mut heap).unwrap();
        let obj = Value::object(crate::object::alloc_object_old_for_fixture(&mut heap).unwrap());
        weak_map_set(wm, &mut heap, obj, n(42)).unwrap();
        assert!(weak_map_has(wm, &mut heap, &obj).unwrap());
        assert_eq!(weak_map_get(wm, &mut heap, &obj).unwrap(), Some(n(42)));
        let other = Value::object(crate::object::alloc_object_old_for_fixture(&mut heap).unwrap());
        assert!(!weak_map_has(wm, &mut heap, &other).unwrap());
    }

    #[test]
    fn weakmap_young_key_and_value_survive_minor_relocation_when_key_rooted() {
        let mut heap = otter_gc::GcHeap::new().expect("gc heap");
        let mut wm = alloc_weak_map(&mut heap).unwrap();
        let mut key = young_object_value(&mut heap);
        let value = young_object_value(&mut heap);
        let key_before = key.as_raw_gc().unwrap();
        let value_before = value.as_raw_gc().unwrap();

        weak_map_set(wm, &mut heap, key, value).unwrap();

        let mut roots = |visitor: &mut otter_gc::BodyTracer<'_>| {
            visitor.handle(&mut wm);
            key.trace_body(visitor);
        };
        heap.collect_minor_with_roots(&mut roots).expect("minor GC");

        let key_after = key.as_raw_gc().unwrap();
        let value_after = weak_map_get(wm, &mut heap, &key)
            .unwrap()
            .and_then(|value| value.as_raw_gc())
            .unwrap();
        assert_ne!(key_after, key_before);
        assert_ne!(value_after, value_before);
        assert!(weak_map_has(wm, &mut heap, &key).unwrap());
    }

    #[test]
    fn weakmap_reverse_chain_survives_copy_and_promotion() {
        let mut heap = otter_gc::GcHeap::new().unwrap();
        // Control the two nursery pauses so the intermediate key starts young.
        heap.set_gc_stress(0, false);
        let tail = alloc_weak_map(&mut heap).unwrap();
        let head = alloc_weak_map(&mut heap).unwrap();
        let first = Value::object(crate::object::alloc_object_old_for_fixture(&mut heap).unwrap());
        let middle = young_object_value(&mut heap);
        weak_map_set(tail, &mut heap, middle, n(42)).unwrap();
        weak_map_set(head, &mut heap, first, middle).unwrap();

        // Both maps and the first key are tenured. Only the second map
        // visited by the collector can make the young key reachable.
        let mut previous = middle.as_raw_gc().unwrap();
        for _ in 0..2 {
            heap.collect_minor(otter_gc::EmptyRoots).unwrap();
            let current = weak_map_get(head, &mut heap, &first).unwrap().unwrap();
            let moved = current.as_raw_gc().unwrap();
            assert_ne!(moved, previous);
            assert_eq!(
                weak_map_get(tail, &mut heap, &current).unwrap(),
                Some(n(42))
            );
            previous = moved;
        }
    }

    #[test]
    fn weakmap_dead_young_key_is_not_observable_after_minor_gc() {
        let mut heap = otter_gc::GcHeap::new().expect("gc heap");
        // Control the minor pause so both unrooted cells are still young.
        heap.set_gc_stress(0, false);
        let scope = HandleScope::new(heap.handle_stack());
        let root = scope.alloc_old(&mut heap, WeakMapBody::default()).unwrap();
        let map = |heap: &GcHeap| Value::from_local(heap, &root).as_weak_map().unwrap();
        let key = young_object_value(&mut heap);
        let value = young_object_value(&mut heap);
        weak_map_set(map(&heap), &mut heap, key, value).unwrap();
        let table = root.read(&heap, |body| body.table.offset());
        heap.collect_minor(otter_gc::EmptyRoots).unwrap();
        assert_eq!(weak_map_len(map(&heap), &heap), 0);
        let fresh = young_object_value(&mut heap);
        assert_eq!(weak_map_get(map(&heap), &mut heap, &fresh).unwrap(), None);
        weak_map_set(map(&heap), &mut heap, fresh, n(5)).unwrap();
        assert_eq!(
            weak_map_get(map(&heap), &mut heap, &fresh).unwrap(),
            Some(n(5))
        );
        assert_eq!(weak_map_len(map(&heap), &heap), 1);
        assert_eq!(root.read(&heap, |body| body.table.offset()), table);
    }

    #[test]
    fn weakset_young_key_survives_minor_relocation_when_rooted() {
        let mut heap = otter_gc::GcHeap::new().expect("gc heap");
        let mut ws = alloc_weak_set(&mut heap).unwrap();
        let mut key = young_object_value(&mut heap);
        let before = key.as_raw_gc().unwrap();

        weak_set_add(ws, &mut heap, key).unwrap();

        let mut roots = |visitor: &mut otter_gc::BodyTracer<'_>| {
            visitor.handle(&mut ws);
            key.trace_body(visitor);
        };
        heap.collect_minor_with_roots(&mut roots).expect("minor GC");

        let after = key.as_raw_gc().unwrap();
        assert_ne!(after, before);
        assert!(weak_set_has(ws, &mut heap, &key).unwrap());
    }

    #[test]
    fn map_string_keys() {
        let mut heap = GcHeap::new().unwrap();
        let roots = HandleScope::new(heap.handle_stack());
        let map = roots.alloc_old(&mut heap, MapBody::default()).unwrap();
        let key = string_key(&roots, &mut heap, "k");
        let value = key(&heap);
        map_set(map.for_store(&heap), &mut heap, value, n(1)).unwrap();
        assert_eq!(
            map_get(map.for_store(&heap), &heap, &key(&heap)),
            Some(n(1))
        );
    }

    #[test]
    fn weak_symbol_identity_and_reachability_follow_the_key_cell() {
        let mut heap = GcHeap::new().unwrap();
        heap.set_gc_stress(0, false);
        let roots = HandleScope::new(heap.handle_stack());
        let map = roots.alloc_old(&mut heap, WeakMapBody::default()).unwrap();
        let set = roots.alloc_old(&mut heap, WeakSetBody::default()).unwrap();
        let map = |heap: &GcHeap| Value::from_local(heap, &map).as_weak_map().unwrap();
        let set = |heap: &GcHeap| Value::from_local(heap, &set).as_weak_set().unwrap();

        let name = JsString::from_str("registered", &mut heap).unwrap();
        let registered = Value::symbol(JsSymbol::registered(&mut heap, name).unwrap());
        assert!(matches!(
            weak_map_set(map(&heap), &mut heap, registered, n(1)),
            Err(CollectionError::NonObjectKey)
        ));
        assert!(matches!(
            weak_set_add(set(&heap), &mut heap, registered),
            Err(CollectionError::NonObjectKey)
        ));

        let name = JsString::from_str("iterator", &mut heap).unwrap();
        let well_known =
            JsSymbol::well_known(&mut heap, crate::symbol::WellKnown::Iterator, name).unwrap();
        let permanent = roots.local(well_known.handle(), &heap);
        let key = Value::symbol(well_known);
        weak_map_set(map(&heap), &mut heap, key, n(8)).unwrap();
        weak_set_add(set(&heap), &mut heap, key).unwrap();
        {
            let keys = HandleScope::new(heap.handle_stack());
            let symbol = JsSymbol::new(&mut heap, None).unwrap();
            let _key = keys.local(symbol.handle(), &heap);
            let key = Value::symbol(symbol);
            let alias = Value::symbol_gc(symbol.handle());
            let value = young_object_value(&mut heap);
            let before = value.as_raw_gc();
            weak_map_set(map(&heap), &mut heap, key, value).unwrap();
            weak_set_add(set(&heap), &mut heap, key).unwrap();
            heap.collect_minor(otter_gc::EmptyRoots).unwrap();
            let after = weak_map_get(map(&heap), &mut heap, &alias)
                .unwrap()
                .unwrap();
            assert_ne!(after.as_raw_gc(), before);
            assert!(weak_set_has(set(&heap), &mut heap, &alias).unwrap());
            assert_eq!(weak_map_len(map(&heap), &heap), 2);
        }
        heap.mark_phase(&mut |_| {}).unwrap();
        run_ephemeron_fixpoint(&mut heap);
        heap.sweep_phase();
        assert_eq!(weak_map_len(map(&heap), &heap), 1);
        assert_eq!(weak_set_len(set(&heap), &heap), 1);
        let key = Value::from_local(&heap, &permanent);
        assert_eq!(
            weak_map_get(map(&heap), &mut heap, &key).unwrap(),
            Some(n(8))
        );
        assert!(weak_set_has(set(&heap), &mut heap, &key).unwrap());
    }

    /// Exercise both weak collections with the same moving keys. Force a
    /// relocation before each growth boundary and again after swap-removal.
    #[test]
    fn weak_tables_rehash_survivors_through_growth_deletion_and_relocation() {
        let mut heap = GcHeap::new().unwrap();
        let roots = HandleScope::new(heap.handle_stack());
        let map = roots.alloc_old(&mut heap, WeakMapBody::default()).unwrap();
        let set = roots.alloc_old(&mut heap, WeakSetBody::default()).unwrap();
        let mut keys = Vec::new();
        for i in 0..64 {
            let key = roots.local(
                crate::object::alloc_fixture_object_with_roots(&mut heap, &mut |_| {}).unwrap(),
                &heap,
            );
            if matches!(i, 4 | 8 | 16 | 32) {
                heap.collect_minor(otter_gc::EmptyRoots).unwrap();
            }
            let value = Value::from_local(&heap, &key);
            weak_map_set(map.for_store(&heap), &mut heap, value, n(i)).unwrap();
            let value = Value::from_local(&heap, &key);
            weak_set_add(set.for_store(&heap), &mut heap, value).unwrap();
            keys.push(key);
        }
        assert_eq!(weak_map_len(map.for_store(&heap), &heap), 64);
        assert_eq!(weak_set_len(set.for_store(&heap), &heap), 64);
        for key in keys.iter().step_by(2) {
            let value = Value::from_local(&heap, key);
            assert!(weak_map_delete(map.for_store(&heap), &mut heap, &value).unwrap());
            assert!(weak_set_delete(set.for_store(&heap), &mut heap, &value).unwrap());
        }
        assert_eq!(weak_map_len(map.for_store(&heap), &heap), 32);
        assert_eq!(weak_set_len(set.for_store(&heap), &heap), 32);
        heap.collect_minor(otter_gc::EmptyRoots).unwrap();
        for (i, key) in keys.iter().enumerate() {
            let value = Value::from_local(&heap, key);
            let kept = i % 2 != 0;
            assert_eq!(
                weak_map_get(map.for_store(&heap), &mut heap, &value).unwrap(),
                kept.then(|| n(i as i32)),
                "wrong value for key {i}"
            );
            assert_eq!(
                weak_set_has(set.for_store(&heap), &mut heap, &value).unwrap(),
                kept,
                "wrong membership for key {i}"
            );
        }
    }
}
