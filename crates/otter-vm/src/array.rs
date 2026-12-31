//! JavaScript array value with dense and sparse indexed storage.
//!
//! Arrays live on the page-based tracing GC. The public handle is a compressed
//! [`otter_gc::Gc<ArrayBody>`]; every read or mutation takes an
//! explicit [`otter_gc::GcHeap`] reference so no thread-local heap
//! lookup can hide a safepoint.
//!
//! # Contents
//! - Dense and sparse indexed storage with array-exotic descriptor state.
//! - [indexed_store] selects immediate, reserved and observable element writes.
//! - [indexed_integrity] shares seal and freeze defaults across present indices.
//! - Joint nursery reservation for dense slabs and their site-tracked shells.
//! - Register literals and rooted inputs share one representation and publication path.
//! - GC-root-aware growth, mutation, bulk-fill, and structural helpers.
//! - JIT-visible compressed slab handle and lengths plus allocation-free plain-slot
//!   completion used after guarded native element misses.
//! - Cached eligibility for present own dense slots with source-realm prototypes.
//! - Allocation-free ordinary tail appends with one length/kind publication
//!   and a separate rooted reservation path for missed probes.
//! - Plain dense bulk appends into rooted, freshly reserved empty storage.
//! - Representation-neutral dense reads through a pinned typed word range.
//!
//! # Invariants
//!
//! - Bulk writes borrow pending inputs exclusively until reservation
//!   finishes. Dense prepend shifts the old prefix only after widening.
//! - Low, contiguous indices live in one GC-owned element slab.
//! - Borrowed dense views retain internal holes and end before collection or
//!   mutation; numeric reads use the existing value-boxing rules.
//! - Large sparse indices live in `sparse_elements` so Array-index
//!   semantics do not force host-sized dense allocations.
//! - Logical length growth leaves a tail of implicit holes. Only indexed
//!   writes reserve backing storage.
//! - Missing-index reads return `undefined`.
//! - Plain and caller-rooted stores share one implementation; pending values
//!   stay traced through backing-store allocation.
//! - Element growth allocates a rooted replacement slab, copies the live
//!   prefix semantically, then publishes its handle, length and layout.
//! - The traced slab handle is the sole location of dense storage. A null
//!   slab has zero dense length and capacity even for a nonempty logical array.
//!   Native code reloads the handle after collection and derives the data
//!   address only for a present slab. Movement preserves all scalar metadata.
//! - Bulk fill proves a writable live length when extending it; writes within
//!   the existing length remain admissible with a read-only length descriptor.
//! - Non-index string and symbol properties live in one managed ordinary
//!   null-prototype expando object; it stores properties, never the receiver.
//! - Rare indexed descriptors, sparse elements and explicit prototype
//!   overrides live behind a separate sidecar. Writes borrow that sidecar
//!   through the heap and publish the shell guard after the mutation.
//! - The rare and expando compressed handles form one aligned 8-byte pair;
//!   a whole prototype lookup proves both absent with one zero-word read.
//! - Plain-slot completion can replace a dense slot or append at the exact
//!   tail without collection. The slab owns the barrier for each incoming element.
//!   Only a new slab handle adds a shell edge. Changing representation
//!   updates the scalar cache without publishing the element a second time.
//! - Native own-element hits admit a prototype-only sidecar after proving the
//!   slot present; descriptor/accessor/sparse baggage invalidates eligibility.
//! - Dense splice mutates its slab through the heap owner so relocated edges
//!   are re-scanned during marking; only inserted edges need insertion barriers.
//!
//! # See also
//!
//! - <https://tc39.es/ecma262/#sec-array-exotic-objects>
//! - [GC API](../../../docs/book/src/engine/gc-api.md)

use crate::heap_read::CurrentEdit as _;
use crate::heap_read::CurrentPayload as _;
use crate::heap_read::{CurrentMutation as _, RootCurrent as _};
mod dense_append;
mod dense_guard;
mod dense_push;
pub(crate) mod elements;
mod expando;
mod indexed_integrity;
mod indexed_snapshot;
mod indexed_store;
mod splice;

#[cfg(test)]
mod splice_tests;
#[cfg(test)]
mod tracing_tests;

pub(crate) use dense_append::append_plain_dense;
pub(crate) use dense_guard::element_family as dense_element_family;
pub(crate) use dense_guard::{DENSE_OWN_GUARD_EXOTIC, DENSE_OWN_GUARD_SHARED};
pub(crate) use dense_push::{append_code_units, try_push_without_collection};
pub(crate) use elements::DenseElementKind;
pub(crate) use expando::{ArrayPropertyKey, classify_property_key, expando_object, own_indices};
use indexed_integrity::IndexedIntegrity;
pub(crate) use indexed_integrity::{set_indexed_integrity_level, test_indexed_integrity_level};
pub(crate) use indexed_snapshot::ArrayIndexedSnapshot;
pub(crate) use indexed_store::{fill_dense_hole, finish_dense_reservation, set_plain_dense_slot};
pub(crate) use splice::DenseSplice;

use hashbrown::HashMap;

use std::cell::Cell;

use crate::Value;
use crate::number::NumberValue;
use crate::object::PropertyFlags;
use otter_gc::BodyTracer;
use otter_gc::GcHeap;
use otter_gc::heap::PendingRoots;

/// Reserved [`otter_gc::SafeTraceable::TYPE_TAG`] for [`ArrayBody`].
///
/// Distinct from global-lexical cells (`0x10`) and objects (`0x11`).
pub const ARRAY_BODY_TYPE_TAG: u8 = 0x12;

/// Heap-shared array handle.
pub type JsArray = otter_gc::Gc<ArrayBody>;

/// GC-allocated storage backing every [`JsArray`] handle.
///
/// The C field order places rare and expando handles in one aligned word;
/// whole named lookup reads it only as a null predicate, never as a GC handle.
#[derive(Debug)]
#[repr(C, align(8))]
pub struct ArrayBody {
    /// Map word: this value cell's type, at body offset 0.
    pub(crate) map: otter_gc::cell_map::TypeMap<ARRAY_BODY_TYPE_TAG>,
    /// Logical `length` property. This may be larger than dense
    /// storage when `length` is assigned directly or when sparse
    /// elements are written. At most `2^32 - 1`, so it fits beside the map
    /// word; read and write it through [`Self::length`] / [`Self::set_length`].
    logical_length: u32,
    /// Lazily-allocated rare/exotic array state. Null for ordinary dense
    /// arrays with default extensibility and no sparse/indexed-accessor
    /// state, so the GC cell only carries the JIT-visible dense storage and
    /// logical length in the common case. The sidecar is its own GC body;
    /// every mutating path reserves it via [`ensure_exotic`] outside the
    /// payload borrow, because creating it allocates.
    pub(crate) exotic: ArrayExoticHandle,
    /// Ordinary null-prototype own storage for non-index string and symbol
    /// properties. Null until the first such property is created. The original
    /// array remains the receiver for every property operation.
    pub(crate) expando: crate::object::JsObject,
    /// Dense element storage in its own GC cell. Null while the array has no
    /// dense storage. Numeric slabs hold raw doubles plus a hole bitmap;
    /// tagged slabs hold ordinary `Value` words.
    ///
    /// Crate-internal callers must go through this module's helpers so
    /// growth allocates. Native loads and allocation plans use this same
    /// compressed edge, including after a collection or snapshot restore.
    pub(crate) slab: elements::ElementSlabHandle,
    /// Live dense length. Authoritative, with a fixed body offset so a
    /// compiled bounds check reads it as one 32-bit load. Dense storage
    /// beyond `u32::MAX` elements is unreachable in practice — growth helpers
    /// cap dense storage far below it.
    dense_len: Cell<u32>,
    /// Writable capacity of the current slab, zero for shared storage.
    dense_cap: Cell<u32>,
    /// JIT-visible [`DenseElementKind`] discriminant for the current slab.
    /// The slab header is authoritative. Adopting a slab publishes this byte
    /// together with its live length and writable capacity.
    dense_kind: Cell<u8>,
    /// Zero while a proved present dense slot has its default own data
    /// semantics. A prototype-only sidecar is legal; other exotic state
    /// blocks native own-slot access. Refreshed by the sidecar mutation owner.
    dense_own_guard: Cell<u8>,
}

const _: () = assert!(std::mem::offset_of!(ArrayBody, map) == 0);

impl otter_gc::SafeTraceable for ArrayBody {
    otter_gc::image_scalars!(
        map,
        logical_length,
        exotic,
        expando,
        slab,
        dense_len,
        dense_cap,
        dense_kind,
        dense_own_guard;
        |_body, _tail| {}
    );
    const TYPE_TAG: u8 = ARRAY_BODY_TYPE_TAG;
    const MAP: otter_gc::cell_map::MapLayout<Self> = otter_gc::cell_map::MapLayout::new(
        otter_gc::cell_map::MapWord::of_type(ARRAY_BODY_TYPE_TAG),
        std::mem::offset_of!(Self, map),
        |body: &Self| body.map.word(),
    );

    /// Visit the three compressed edges without reading the slab. Only
    /// mutations to indexed storage change the shell's scalar layout.
    /// Restore rebuilds the own-slot guard after indexed host metadata returns.
    fn trace_slots_safe(&mut self, visitor: &mut BodyTracer<'_>) {
        if !self.slab.is_null() {
            visitor.handle(&mut self.slab);
        }
        if !self.exotic.is_null() {
            visitor.handle(&mut self.exotic);
        }
        if !self.expando.is_null() {
            visitor.handle(&mut self.expando);
        }
    }

    const SNAPSHOT_HANDLES: bool = true;
    const CONCURRENT_MARKING: bool = true;

    /// Marking reads only the handles. The mutator owns the element cache.
    fn trace_concurrent_snapshot(
        snapshot: otter_gc::trace::ConcurrentSnapshot<'_, Self>,
        visit: &mut otter_gc::raw::ConcurrentSlotVisitor<'_>,
    ) -> bool {
        use otter_gc::gc_field;
        visit(snapshot.handle(gc_field!(ArrayBody, slab)));
        visit(snapshot.handle(gc_field!(ArrayBody, exotic)));
        visit(snapshot.handle(gc_field!(ArrayBody, expando)));
        true
    }
}

impl Default for ArrayBody {
    fn default() -> Self {
        Self {
            map: otter_gc::cell_map::TypeMap::NEW,
            slab: elements::ElementSlabHandle::null(),
            logical_length: 0,
            exotic: ArrayExoticHandle::null(),
            expando: crate::object::JsObject::null(),
            dense_len: Cell::new(0),
            dense_cap: Cell::new(0),
            dense_kind: Cell::new(DenseElementKind::Empty as u8),
            dense_own_guard: Cell::new(0),
        }
    }
}

/// Copy only the facts needed by a shell. No slab reference or pointer
/// crosses the boundary between inspecting storage and publishing its edge.
#[derive(Clone, Copy)]
struct DenseLayout {
    len: u32,
    capacity: u32,
    kind: DenseElementKind,
    shared: bool,
}

impl crate::heap_read::RootData for DenseLayout {}

impl DenseLayout {
    #[inline]
    fn from_slab(slab: &elements::ElementSlabBody) -> Self {
        let shared = slab.is_shared();
        Self {
            len: slab.len() as u32,
            capacity: if shared { 0 } else { slab.capacity() as u32 },
            kind: slab.kind(),
            shared,
        }
    }

    #[inline]
    fn read(heap: &GcHeap, slab: elements::ElementSlabHandle) -> Self {
        if slab.is_null() {
            Self {
                len: 0,
                capacity: 0,
                kind: DenseElementKind::Empty,
                shared: false,
            }
        } else {
            heap.read_payload(slab, Self::from_slab)
        }
    }
}

impl ArrayBody {
    /// A fresh dense array over its own private tagged `slab` of `len`
    /// live elements (null for none), with `expando` preset: every cached
    /// field as [`Self::adopt_slab`] would leave it, written once.
    pub(crate) fn fresh_dense_tagged(
        slab: elements::ElementSlabHandle,
        len: usize,
        expando: crate::object::JsObject,
    ) -> Self {
        let kind = if slab.is_null() {
            DenseElementKind::Empty
        } else {
            DenseElementKind::Tagged
        };
        Self {
            map: otter_gc::cell_map::TypeMap::NEW,
            slab,
            logical_length: len as u32,
            exotic: ArrayExoticHandle::null(),
            expando,
            dense_len: Cell::new(len as u32),
            dense_cap: Cell::new(len as u32),
            dense_kind: Cell::new(kind as u8),
            dense_own_guard: Cell::new(0),
        }
    }

    /// Logical `length` property.
    #[inline]
    #[must_use]
    pub(crate) fn length(&self) -> usize {
        self.logical_length as usize
    }

    /// Store the logical `length`; an array length never exceeds `2^32 - 1`.
    #[inline]
    pub(crate) fn set_length(&mut self, length: usize) {
        debug_assert!(u32::try_from(length).is_ok(), "array length {length}");
        self.logical_length = length as u32;
    }

    /// Shared slabs advertise no writable capacity. The guard is installed
    /// with the edge and preserved across sidecar changes and relocation.
    #[inline]
    fn shared_slab(&self) -> bool {
        self.dense_own_guard.get() & DENSE_OWN_GUARD_SHARED != 0
    }

    #[cfg(any(test, debug_assertions))]
    pub(crate) fn element_cache_is_current(&self, heap: &GcHeap) -> bool {
        let layout = DenseLayout::read(heap, self.slab);
        self.dense_cap.get() == layout.capacity
            && self.dense_len.get() == layout.len
            && self.dense_kind() == layout.kind
            && self.dense_own_guard.get() == self.checked_guard(heap, layout.shared)
    }

    /// A join may cross a collecting allocation between its two reads.
    /// Retain the slab itself and reject a hole outside the live prefix.
    pub(crate) fn join_slab(&self, count: usize) -> Option<elements::ElementSlabHandle> {
        (self.exotic.is_null()
            && self.dense_kind() == DenseElementKind::Tagged
            && count <= self.dense_len()
            && !self.slab.is_null())
        .then_some(self.slab)
    }

    /// Borrow one representation and its complete live prefix for a
    /// noncollecting operation. No slab reference survives the callback.
    #[inline(always)]
    pub(crate) fn with_dense<R>(
        &self,
        heap: &GcHeap,
        visit: impl FnOnce(Option<&elements::SlabRead<'_>>) -> R,
    ) -> R {
        if self.slab.is_null() {
            visit(None)
        } else {
            elements::read_slab(heap, self.slab, |slab| visit(Some(slab)))
        }
    }

    /// Read a present slot or its internal hole sentinel.
    #[inline(always)]
    pub(crate) fn dense_value(&self, heap: &GcHeap, index: usize) -> Option<Value> {
        if index >= self.dense_len() {
            return None;
        }
        elements::read_slab(heap, self.slab, |slab| slab.get(index))
    }

    /// A complete own data read when no exotic slots or holes intervene.
    #[inline]
    pub(crate) fn plain_dense_element(&self, heap: &GcHeap, idx: usize) -> Option<Value> {
        if !self.exotic.is_null() {
            return None;
        }
        let value = self.dense_value(heap, idx)?;
        (!value.is_hole()).then_some(value)
    }

    #[cfg(test)]
    pub(crate) fn dense_values(&self, heap: &GcHeap) -> Vec<Value> {
        self.with_dense(heap, |slab| {
            slab.map_or_else(Vec::new, elements::SlabRead::to_vec)
        })
    }

    #[inline]
    pub(crate) fn dense_kind(&self) -> DenseElementKind {
        DenseElementKind::from_raw(self.dense_kind.get()).expect("invalid dense element kind")
    }

    /// Number of live dense elements.
    #[inline]
    pub(crate) fn dense_len(&self) -> usize {
        self.dense_len.get() as usize
    }

    /// Values the current slab can hold without growing.
    #[inline]
    pub(crate) fn dense_capacity(&self) -> usize {
        self.dense_cap.get() as usize
    }

    #[inline]
    fn adopt_slab(&mut self, slab: elements::ElementSlabHandle, heap: &GcHeap) {
        self.install_slab(slab, DenseLayout::read(heap, slab));
    }

    #[inline]
    fn install_slab(&mut self, slab: elements::ElementSlabHandle, layout: DenseLayout) {
        self.slab = slab;
        self.publish_layout(layout);
    }

    #[inline]
    fn publish_layout(&self, layout: DenseLayout) {
        self.dense_len.set(layout.len);
        self.dense_cap.set(layout.capacity);
        self.dense_kind.set(layout.kind as u8);
        self.dense_own_guard
            .set(self.guard_for_storage(layout.shared));
    }
}

#[inline]
fn replace_slab(heap: &mut GcHeap, owner: JsArray, slab: elements::ElementSlabHandle) {
    let layout = DenseLayout::read(heap, slab);
    heap.store_with(owner, slab, layout, ArrayBody::install_slab);
}

/// Install a replacement after its initializer has filled every live slot.
/// Both handles stay rooted through publication of the owner edge and caches.
fn publish_replacement(
    heap: &mut GcHeap,
    owner: &otter_gc::Local<'_, ArrayBody>,
    slab: &otter_gc::Local<'_, elements::ElementSlabBody>,
    len: usize,
) {
    let layout = slab.read(heap, DenseLayout::from_slab);
    debug_assert_eq!(layout.len as usize, len);
    owner.store_field(heap, slab, otter_gc::gc_field!(ArrayBody, slab));
    owner.read(heap, |body| body.publish_layout(layout));
    owner
        .borrow_mut(heap)
        .change_scalar(len, ArrayBody::set_length);
}

/// Byte offset of the cached dense length within [`ArrayBody`].
pub(crate) const ARRAY_BODY_DENSE_LEN_OFFSET: usize = std::mem::offset_of!(ArrayBody, dense_len);

/// Byte offset of the cached [`DenseElementKind`] discriminant.
pub(crate) const ARRAY_BODY_DENSE_KIND_OFFSET: usize = std::mem::offset_of!(ArrayBody, dense_kind);
/// Byte offset of the cached present-own-slot eligibility guard.
pub(crate) const ARRAY_BODY_DENSE_OWN_GUARD_OFFSET: usize =
    std::mem::offset_of!(ArrayBody, dense_own_guard);

/// Byte offset of the compressed dense slab handle.
pub(crate) const ARRAY_BODY_SLAB_OFFSET: usize = std::mem::offset_of!(ArrayBody, slab);
/// Byte offset of the compressed exotic-sidecar handle.
pub(crate) const ARRAY_BODY_EXOTIC_OFFSET: usize = std::mem::offset_of!(ArrayBody, exotic);
/// Byte offset of the compressed own non-index storage handle.
pub(crate) const ARRAY_BODY_EXPANDO_OFFSET: usize = std::mem::offset_of!(ArrayBody, expando);
pub(crate) const ARRAY_BODY_DENSE_CAP_OFFSET: usize = std::mem::offset_of!(ArrayBody, dense_cap);

// The whole-lookup word contains exactly two initialized compressed handles;
// it never includes slab state or padding, and both edges remain separately traced.
const _: () = {
    assert!(std::mem::size_of::<ArrayExoticHandle>() == 4);
    assert!(std::mem::size_of::<crate::object::JsObject>() == 4);
    assert!(ARRAY_BODY_EXPANDO_OFFSET == ARRAY_BODY_EXOTIC_OFFSET + 4);
    assert!(ARRAY_BODY_DENSE_OWN_GUARD_OFFSET == ARRAY_BODY_DENSE_KIND_OFFSET + 1);
    assert!((otter_gc::header::HEADER_SIZE + ARRAY_BODY_EXOTIC_OFFSET).is_multiple_of(8));
    assert!(std::mem::align_of::<ArrayBody>() == 8);
    assert!(std::mem::size_of::<ArrayBody>() == 32);
};

/// Native guard literal for terminal tagged dense storage.
pub(crate) const DENSE_ELEMENT_KIND_TAGGED: u32 = DenseElementKind::Tagged as u32;

/// Native guard literal for a hole-free Int32 dense prefix.
pub(crate) const DENSE_ELEMENT_KIND_PACKED_INT32: u32 = DenseElementKind::PackedInt32 as u32;
/// Native guard literal for a hole-free unboxed-double dense prefix.
pub(crate) const DENSE_ELEMENT_KIND_PACKED_DOUBLE: u32 = DenseElementKind::PackedDouble as u32;
/// JIT-visible discriminant of numeric dense storage with holes.
pub(crate) const DENSE_ELEMENT_KIND_HOLEY_INT32: u32 = DenseElementKind::HoleyInt32 as u32;
pub(crate) const DENSE_ELEMENT_KIND_HOLEY_DOUBLE: u32 = DenseElementKind::HoleyDouble as u32;

/// Reserved [`otter_gc::SafeTraceable::TYPE_TAG`] for [`ArrayExoticSlots`].
pub const ARRAY_EXOTIC_SLOTS_TYPE_TAG: u8 = 0x38;

/// Handle to an array's rare/exotic sidecar.
pub(crate) type ArrayExoticHandle = otter_gc::Gc<ArrayExoticSlots>;

/// Cold sidecar for Array exotic features that are absent from ordinary dense
/// arrays. Its own GC body, so an array that has one still owns nothing
/// outside the heap.
#[derive(Debug)]
pub(crate) struct ArrayExoticSlots {
    /// Sparse array-indexed own elements.
    ///
    /// Large holes do not force a dense allocation proportional to length.
    sparse_elements: Option<HashMap<usize, Value>>,
    /// Indexed accessor descriptors; each optional callable is collector traced.
    accessors: Option<HashMap<u32, (Option<Value>, Option<Value>)>>,
    /// Per-index exceptions to the current indexed integrity level.
    property_flags: Option<HashMap<u32, PropertyFlags>>,
    /// The Array length descriptor has become non-writable.
    length_nonwritable: bool,
    /// One monotone policy for all present indices. Kept in the page
    /// image with the rest of the scalar state.
    integrity: IndexedIntegrity,
    /// Per-instance `[[Prototype]]` override for Array exotic
    /// objects constructed through subclassing. A hole selects the
    /// realm `%Array.prototype%`. An explicit null is a valid override.
    prototype_override: Value,
}

/// Byte offset of [`ArrayBody::length`] from the body start (after the GC
/// header). The baseline JIT reads this for the `arr.length` fast path after
/// guarding the receiver body tag.
pub const ARRAY_BODY_LENGTH_OFFSET: usize = std::mem::offset_of!(ArrayBody, logical_length);

impl ArrayExoticSlots {
    pub(crate) fn visit_function_ids(&self, visitor: &mut dyn FnMut(u32)) {
        if let Some(entries) = &self.sparse_elements {
            for value in entries.values() {
                crate::code_liveness::visit_value(value, visitor);
            }
        }
        if let Some(entries) = &self.accessors {
            for (getter, setter) in entries.values() {
                if let Some(value) = getter {
                    crate::code_liveness::visit_value(value, visitor);
                }
                if let Some(value) = setter {
                    crate::code_liveness::visit_value(value, visitor);
                }
            }
        }
        crate::code_liveness::visit_value(&self.prototype_override, visitor);
    }

    pub(crate) fn snapshot_content_summary(&self) -> String {
        format!(
            "sparse:{} accessors:{} flags:{}",
            self.sparse_elements.as_ref().map_or(0, |m| m.len()),
            self.accessors.as_ref().map_or(0, |m| m.len()),
            self.property_flags.as_ref().map_or(0, |m| m.len()),
        )
    }

    pub(crate) fn is_empty_for_snapshot(&self) -> bool {
        self.sparse_elements.is_none() && self.accessors.is_none()
    }
}

impl otter_gc::trace::SeverRestoredPayload for ArrayExoticSlots {
    /// The image omits host containers. Initialize all three before the first
    /// typed borrow. The indexed snapshot restores any property flags later.
    fn sever_restored_payload(mut body: otter_gc::trace::Restoring<'_, Self>) {
        body.write(otter_gc::gc_field!(Self, sparse_elements), None);
        body.write(otter_gc::gc_field!(Self, accessors), None);
        body.write(otter_gc::gc_field!(Self, property_flags), None);
    }
}

impl otter_gc::SafeTraceable for ArrayExoticSlots {
    otter_gc::image_scalars!(
        length_nonwritable,
        integrity,
        prototype_override;
        skip sparse_elements, accessors, property_flags;
        |_body, _tail| {}
    );
    const TYPE_TAG: u8 = ARRAY_EXOTIC_SLOTS_TYPE_TAG;

    fn trace_slots_safe(&mut self, visitor: &mut BodyTracer<'_>) {
        // Mutable visits throughout so moving collections and page-image
        // relocation can rewrite every slot in place.
        if let Some(sparse) = &mut self.sparse_elements {
            for value in sparse.values_mut() {
                value.trace_body(visitor);
            }
        }
        if let Some(accessors) = &mut self.accessors {
            for (getter, setter) in accessors.values_mut() {
                if let Some(g) = getter {
                    g.trace_body(visitor);
                }
                if let Some(s) = setter {
                    s.trace_body(visitor);
                }
            }
        }
        self.prototype_override.trace_body(visitor);
    }
}

/// Give `arr` an exotic sidecar if it does not have one.
///
/// Creating the sidecar allocates, and an allocation can move the array,
/// so this runs outside the payload borrow with `arr` rooted. Pending
/// values the caller is about to store go through `external_visit`, which
/// is live for the same allocation. A no-op after the first call.
///
/// # Errors
/// Propagates [`otter_gc::OutOfMemory`].
fn ensure_exotic(
    arr: &mut JsArray,
    heap: &mut GcHeap,
    external_visit: &mut PendingRoots<'_>,
) -> Result<ArrayExoticHandle, otter_gc::OutOfMemory> {
    let sidecar = heap.read_payload(*arr, |body| body.exotic);
    if !sidecar.is_null() {
        return Ok(sidecar);
    }
    let mut visit = |visitor: &mut otter_gc::BodyTracer<'_>| {
        external_visit(visitor);
        visitor.handle(arr);
    };
    let sidecar = heap.alloc_variable_with_roots(
        ArrayExoticSlots {
            sparse_elements: None,
            accessors: None,
            property_flags: None,
            length_nonwritable: false,
            integrity: IndexedIntegrity::Extensible,
            prototype_override: Value::hole(),
        },
        0,
        &mut visit,
    )?;
    heap.store_field(*arr, sidecar, |body| &mut body.exotic);
    Ok(sidecar)
}

/// Borrow just the existing sidecar for a removal. Never allocate or
/// follow a raw sidecar address through a mutable shell borrow.
#[inline]
fn edit_existing_exotic<A: crate::heap_read::RootData, R: Default>(
    arr: JsArray,
    heap: &mut GcHeap,
    args: A,
    edit: fn(&mut ArrayExoticSlots, A) -> R,
) -> R {
    let sidecar = heap.read_payload(arr, |body| body.exotic);
    if sidecar.is_null() {
        R::default()
    } else {
        let result = heap.edit_current(sidecar, args, edit);
        heap.read_payload(arr, |body| body.refresh_dense_own_guard(heap));
        result
    }
}

fn remove_entry<K: Eq + std::hash::Hash, V>(entries: &mut Option<HashMap<K, V>>, key: K) -> bool {
    let Some(map) = entries else { return false };
    let removed = map.remove(&key).is_some();
    if map.is_empty() {
        *entries = None;
    }
    removed
}

fn retain_entries<K, V>(entries: &mut Option<HashMap<K, V>>, keep: impl Fn(&K) -> bool) {
    if let Some(map) = entries {
        map.retain(|key, _| keep(key));
        if map.is_empty() {
            *entries = None;
        }
    }
}

impl ArrayBody {
    /// The shared heap borrow excludes sidecar replacement and movement.
    /// Only the result of the operation can leave this scope.
    #[inline(always)]
    fn with_exotic<R>(
        &self,
        heap: &GcHeap,
        visit: impl FnOnce(Option<&ArrayExoticSlots>) -> R,
    ) -> R {
        if self.exotic.is_null() {
            visit(None)
        } else {
            heap.read_payload(self.exotic, |slots| visit(Some(slots)))
        }
    }

    #[inline]
    fn beyond_dense_limit(&self, idx: usize) -> bool {
        idx >= MAX_DENSE_INDEX || idx.saturating_sub(self.dense_len()) > MAX_DENSE_GAP
    }
}

/// Read the Array exotic's per-instance `[[Prototype]]` override.
pub(crate) fn prototype_override(arr: JsArray, heap: &GcHeap) -> Option<Value> {
    heap.read_payload(arr, |body| {
        body.with_exotic(heap, |slots| {
            let value = slots?.prototype_override;
            (!value.is_hole()).then_some(value)
        })
    })
}

/// Prove default-realm prototype ownership and absence of instance property state.
/// Both rare indexed state and the managed named bag must be absent before an
/// inherited method path can skip receiver lookup.
pub(crate) fn is_ordinary_dense(arr: JsArray, heap: &GcHeap) -> bool {
    heap.read_payload(arr, |body| body.exotic.is_null() && body.expando.is_null())
}

/// Prove the absence of rare indexed state after the callable is already resolved.
/// Named storage cannot affect dense index data or default prototype ownership.
pub(crate) fn is_ordinary_indexed(arr: JsArray, heap: &GcHeap) -> bool {
    heap.read_payload(arr, |body| body.exotic.is_null())
}

/// Set the Array exotic's per-instance `[[Prototype]]` override.
///
/// Spec: §10.4.2 Array exotic objects still have ordinary
/// `[[GetPrototypeOf]]` / `[[SetPrototypeOf]]`; subclassing Array
/// needs a per-object slot rather than a realm-level intrinsic
/// fallback.
///
/// <https://tc39.es/ecma262/#sec-array-exotic-objects>
pub(crate) fn set_prototype_override(
    arr: JsArray,
    heap: &mut GcHeap,
    proto: Option<Value>,
) -> Result<(), otter_gc::OutOfMemory> {
    // The sidecar allocates, so it is reserved here, outside the payload
    // borrow below. This may move `arr`, which is why the local is `mut`.
    let mut arr = arr;
    let mut proto = proto.unwrap_or_else(Value::hole);
    let mut roots = |visitor: &mut otter_gc::BodyTracer<'_>| proto.trace_body(visitor);
    let sidecar = ensure_exotic(&mut arr, heap, &mut roots)?;
    heap.store_field(sidecar, proto, |slots| &mut slots.prototype_override);
    Ok(())
}

/// Allocate an old-space empty array for raw GC fixtures.
///
/// # Errors
///
/// Returns [`otter_gc::OutOfMemory`] if the array shell allocation
/// would exceed the configured heap cap.
#[cfg(test)]
pub(crate) fn alloc_array_old_for_fixture(
    heap: &mut GcHeap,
) -> Result<JsArray, otter_gc::OutOfMemory> {
    heap.alloc_old(ArrayBody::default())
}

/// Allocate a fresh array with no own elements and the given logical length.
pub(crate) fn alloc_array_with_roots(
    heap: &mut GcHeap,
    len: u32,
    external_visit: &mut PendingRoots<'_>,
) -> Result<JsArray, otter_gc::OutOfMemory> {
    let body = ArrayBody {
        logical_length: len,
        ..ArrayBody::default()
    };
    heap.alloc_with_roots(body, external_visit)
}

/// Construct an old-space fixture array from initial elements.
///
/// # Errors
///
/// Returns [`otter_gc::OutOfMemory`] if either the array shell or
/// off-slot dense storage reservation would exceed the heap cap.
#[cfg(test)]
pub(crate) fn from_elements_old_for_fixture(
    heap: &mut GcHeap,
    values: impl IntoIterator<Item = Value>,
) -> Result<JsArray, otter_gc::OutOfMemory> {
    let mut collected: Vec<Value> = values.into_iter().collect();
    let length = collected.len();
    let kind = initial_dense_kind(&collected);
    let slab = slab_from_values(
        heap,
        &mut collected,
        kind,
        otter_gc::SitePlacement::Young(0),
        &mut |_| {},
    )?;
    let mut body = ArrayBody::default();
    body.set_length(length);
    body.adopt_slab(slab, heap);
    heap.alloc_old(body)
}

/// Construct an array from initial elements through the young-generation
/// allocation path.
///
/// The caller-provided roots cover interpreter/runtime slots. The allocation
/// API also traces the pending [`ArrayBody`] payload itself, so the copied
/// element values are visible if a collection runs before the array shell is
/// materialised.
pub(crate) fn from_elements_with_roots(
    heap: &mut GcHeap,
    values: impl IntoIterator<Item = Value>,
    external_visit: &mut PendingRoots<'_>,
) -> Result<JsArray, otter_gc::OutOfMemory> {
    let mut collected: smallvec::SmallVec<[Value; 8]> = values.into_iter().collect();
    from_values_with_roots(
        heap,
        &mut collected,
        otter_gc::SitePlacement::Young(0),
        external_visit,
    )
}

/// Construct an array from an already materialized element vector at
/// `placement`: the shell carries a tracking site, and a tenured site's slab
/// and shell are both born old.
///
/// This is the array-literal fast boundary: bytecode/JIT callers have already
/// copied source registers into owned storage, so taking the vector directly
/// avoids a second transient argument container before the GC allocation.
pub(crate) fn from_values_with_roots(
    heap: &mut GcHeap,
    collected: &mut [Value],
    placement: otter_gc::SitePlacement,
    external_visit: &mut PendingRoots<'_>,
) -> Result<JsArray, otter_gc::OutOfMemory> {
    let length = collected.len();
    let kind = initial_dense_kind(collected);
    if length != 0
        && let otter_gc::SitePlacement::Young(site) = placement
        && let Some(array) = try_place_dense_array(
            heap,
            length,
            kind,
            site,
            elements::SlabInit::Grouped(collected),
        )
    {
        return Ok(array);
    }
    let slab_placement = if placement == otter_gc::SitePlacement::Old {
        otter_gc::SitePlacement::Old
    } else {
        otter_gc::SitePlacement::Young(0)
    };
    let slab = slab_from_values(heap, collected, kind, slab_placement, external_visit)?;
    let mut body = ArrayBody {
        ..Default::default()
    };
    body.set_length(length);
    body.adopt_slab(slab, heap);
    alloc_body_with_adopted_elements(heap, body, placement, external_visit)
}

/// A shell and its backing store must fit together. A refusal cannot have
/// consumed a slab, activated a site, or overwritten an aliased source.
pub(crate) fn try_place_register_array(
    heap: &mut GcHeap,
    values: crate::literal_allocation::LiteralRegisters<'_>,
    placement: otter_gc::SitePlacement,
) -> Option<JsArray> {
    if values.len() == 0 {
        let mut body = ArrayBody::default();
        body.adopt_slab(elements::ElementSlabHandle::null(), heap);
        return heap.try_alloc_no_collect(body);
    }
    let otter_gc::SitePlacement::Young(site) = placement else {
        return None;
    };
    let kind = dense_kind(values.iter());
    try_place_dense_array(
        heap,
        values.len(),
        kind,
        site,
        elements::SlabInit::Registers(values),
    )
}

/// One reservation covers both cells. The slab writer publishes its live
/// prefix and the birth barrier visits tagged edges during marking. Only the
/// shell carries the allocation site, and its sole edge is the young slab.
fn try_place_dense_array(
    heap: &mut GcHeap,
    len: usize,
    kind: DenseElementKind,
    site: u16,
    input: elements::SlabInit<'_, '_>,
) -> Option<JsArray> {
    let extra = elements::ElementSlabBody::trailing_bytes(len, kind);
    let bytes = GcHeap::cell_bytes::<elements::ElementSlabBody>(extra);
    if bytes > otter_gc::page::LARGE_OBJECT_THRESHOLD {
        return None;
    }
    let table = heap.trace_table();
    if !table.registered_as::<ArrayBody>() || !table.registered_as::<elements::ElementSlabBody>() {
        return None;
    }
    let mut carve = heap.carve(bytes + GcHeap::cell_bytes::<ArrayBody>(0))?;
    let slab = carve.place_inline_storage(
        elements::ElementSlabBody::new(len, kind),
        elements::ElementInput(input),
    );
    let mut body = ArrayBody::default();
    body.set_length(len);
    body.install_slab(
        slab,
        DenseLayout {
            len: len as u32,
            capacity: len as u32,
            kind,
            shared: false,
        },
    );
    Some(carve.finish_with_owner(body, site))
}

/// `Array.prototype.slice` of a plain array over a range of present dense
/// elements: one slab of the source's representation sized to the range,
/// with its words copied under a fresh shell. The range is evaluated against
/// the logical length, and an implicit hole falls outside the dense prefix.
/// `None` leaves the operation to ordinary indexed reads. The allocations
/// rewrite the `source` root slot if it moves.
pub(crate) fn slice_plain_dense(
    heap: &mut GcHeap,
    source: &mut JsArray,
    range: impl FnOnce(usize) -> std::ops::Range<usize>,
    external_visit: &mut PendingRoots<'_>,
) -> Option<Result<JsArray, otter_gc::OutOfMemory>> {
    let (start, count, kind, slab) = heap.read_payload(*source, |body| {
        if !body.exotic.is_null() {
            return None;
        }
        let len = body.length();
        let range = range(len);
        let start = range.start.min(len);
        let end = range.end.min(len).max(start);
        if start != end
            && (end > body.dense_len()
                || body.slab.is_null()
                || elements::read_slab(heap, body.slab, |slab| slab.has_hole_in(start, end)))
        {
            return None;
        }
        Some((start, end - start, body.dense_kind().packed(), body.slab))
    })?;
    if count == 0 {
        return Some(from_values_with_roots(
            heap,
            &mut [],
            otter_gc::SitePlacement::Young(0),
            external_visit,
        ));
    }
    let scope = otter_gc::HandleScope::new(heap.handle_stack());
    let mut visit = |visitor: &mut otter_gc::BodyTracer<'_>| {
        external_visit(visitor);
        visitor.handle(source);
    };
    let slab = match elements::alloc_initialized_slab(
        heap,
        count,
        kind,
        otter_gc::SitePlacement::Young(0),
        &mut visit,
        elements::SlabInit::Range {
            source: scope.local(slab, heap),
            start,
            count,
        },
    ) {
        Ok(slab) => slab,
        Err(error) => return Some(Err(error)),
    };
    let mut body = ArrayBody::default();
    body.set_length(count);
    body.adopt_slab(slab, heap);
    Some(alloc_body_with_adopted_elements(
        heap,
        body,
        otter_gc::SitePlacement::Young(0),
        &mut visit,
    ))
}

/// Allocation-buffer bytes [`place_tagged_array`] takes for `len` elements:
/// the shell and, for a non-empty array, its slab.
pub(crate) fn tagged_array_cell_bytes(len: usize) -> usize {
    let slab = if len == 0 {
        0
    } else {
        GcHeap::cell_bytes::<elements::ElementSlabBody>(elements::ElementSlabBody::trailing_bytes(
            len,
            DenseElementKind::Tagged,
        ))
    };
    GcHeap::cell_bytes::<ArrayBody>(0) + slab
}

/// Place tagged values and their owner in the same nursery group. A short
/// result initializes the exact slab directly from the stack. Longer results
/// extend a private live prefix in bounded batches. Each batch releases its
/// word borrow before placing any further children in the remaining space.
pub(crate) fn place_tagged_array<const BATCH: usize>(
    mut carve: otter_gc::CellCarve<'_>,
    len: usize,
    expando: crate::object::JsObject,
    mut element: impl FnMut(&mut otter_gc::CellCarve<'_>, usize) -> Value,
) -> JsArray {
    const { assert!(BATCH > 0) };
    let mut batch = [Value::UNDEFINED; BATCH];
    let new_slab = || elements::ElementSlabBody::new(len, DenseElementKind::Tagged);
    let slab = if len == 0 {
        elements::ElementSlabHandle::null()
    } else if len <= BATCH {
        let values = &mut batch[..len];
        for (index, slot) in values.iter_mut().enumerate() {
            *slot = element(&mut carve, index);
        }
        carve.place_inline_storage(
            new_slab(),
            elements::ElementInput(elements::SlabInit::Grouped(values)),
        )
    } else {
        let slab = carve.place_inline_storage(
            new_slab(),
            elements::ElementInput(elements::SlabInit::Prefix(None)),
        );
        for start in (0..len).step_by(BATCH) {
            let values = &mut batch[..BATCH.min(len - start)];
            for (offset, slot) in values.iter_mut().enumerate() {
                *slot = element(&mut carve, start + offset);
            }
            crate::heap_read::install_group_words(
                &mut carve,
                slab,
                values,
                start,
                |body, words, values, start| {
                    elements::SlabMut::new(body, words).splice(
                        start,
                        0,
                        values,
                        DenseElementKind::Tagged,
                    );
                },
            );
        }
        slab
    };
    let body = ArrayBody::fresh_dense_tagged(slab, len, expando);
    #[cfg(debug_assertions)]
    debug_assert!(body.element_cache_is_current(carve.heap()));
    let array = carve.place(body, 0, |_| {});
    debug_assert_eq!(carve.remaining(), 0);
    let heap = carve.finish();
    if heap.marking().is_marking() && !expando.is_null() {
        heap.record_write(array, &expando);
    }
    array
}

/// Allocate a slab sized to `values` and copy them in.
///
/// The values are rooted across the allocation — they are ordinary
/// `Value`s on the caller's stack, and a collection here would otherwise
/// leave the copies naming pre-move objects.
fn slab_from_values(
    heap: &mut GcHeap,
    values: &mut [Value],
    kind: DenseElementKind,
    placement: otter_gc::SitePlacement,
    external_visit: &mut PendingRoots<'_>,
) -> Result<elements::ElementSlabHandle, otter_gc::OutOfMemory> {
    if values.is_empty() {
        return Ok(elements::ElementSlabHandle::null());
    }
    let count = values.len();
    let pending = std::cell::RefCell::new(values);
    elements::alloc_initialized_slab(
        heap,
        count,
        kind,
        placement,
        &mut |visitor| {
            external_visit(visitor);
            for value in pending.borrow_mut().iter_mut() {
                value.trace_body(visitor);
            }
        },
        elements::SlabInit::Values(&pending),
    )
}

/// Dense kind of a boilerplate slab holding `values`.
pub(crate) fn boilerplate_kind(values: &[Value]) -> DenseElementKind {
    initial_dense_kind(values)
}

fn initial_dense_kind(values: &[Value]) -> DenseElementKind {
    dense_kind(values.iter().copied())
}

fn dense_kind(values: impl Iterator<Item = Value>) -> DenseElementKind {
    let mut kind = DenseElementKind::PackedInt32;
    for value in values {
        kind = kind.join(dense_kind_for_value(value));
        if kind == DenseElementKind::Tagged {
            break;
        }
    }
    kind
}

#[inline]
fn dense_kind_for_value(value: Value) -> DenseElementKind {
    if value.is_int32() {
        DenseElementKind::PackedInt32
    } else if value.is_hole() {
        DenseElementKind::HoleyInt32
    } else if value.is_number() {
        DenseElementKind::PackedDouble
    } else {
        DenseElementKind::Tagged
    }
}

/// Allocate an [`ArrayBody`] whose dense element slab has already been
/// materialized and adopted by the body.
///
/// The slab was accounted when it was allocated. The common path now tries a
/// no-collect young allocation for the array shell; any miss falls back to the
/// rooted allocator, which traces the pending body and its slab handle.
fn alloc_body_with_adopted_elements(
    heap: &mut GcHeap,
    body: ArrayBody,
    placement: otter_gc::SitePlacement,
    external_visit: &mut PendingRoots<'_>,
) -> Result<JsArray, otter_gc::OutOfMemory> {
    match heap.try_alloc_no_collect_or_return(body, placement) {
        Ok(array) => Ok(array),
        Err(body) => heap.alloc_trailing_at_site_with_roots_initialized(
            body,
            0,
            placement,
            external_visit,
            |_, _| {},
        ),
    }
}

/// Length in elements (O(1)).
#[must_use]
pub fn len(arr: JsArray, heap: &otter_gc::GcHeap) -> usize {
    heap.read_payload(arr, |body| body.length())
}

/// `true` for an empty array.
#[must_use]
pub fn is_empty(arr: JsArray, heap: &otter_gc::GcHeap) -> bool {
    len(arr, heap) == 0
}

/// Current physical representation of the array's dense prefix.
#[must_use]
#[cfg(test)]
pub(crate) fn dense_element_kind(arr: JsArray, heap: &otter_gc::GcHeap) -> DenseElementKind {
    heap.read_payload(arr, ArrayBody::dense_kind)
}

/// The shell's typed edges are current under its pin. Resolve only the
/// chosen child, without importing its offset a second time. Keep a
/// miss in the slot's native hole encoding until the public operation.
#[inline(always)]
fn indexed_slot<const CHECK_ACCESSORS: bool>(arr: JsArray, heap: &GcHeap, idx: usize) -> Value {
    crate::heap_read::inspect(heap, arr, move |parent| {
        #[cfg(debug_assertions)]
        debug_assert!(
            parent.read(|body| body.element_cache_is_current(heap)),
            "stale dense-element cache on array read"
        );
        let (len, slab, exotic) = crate::heap_read::array_storage(parent);
        let dense = if idx < len {
            elements::SlabRead::with_pin(slab.expect("dense backing"), |slots| {
                slots.get(idx).expect("live prefix")
            })
        } else {
            Value::hole()
        };
        let Some(exotic) = exotic else { return dense };
        if !CHECK_ACCESSORS && !dense.is_hole() {
            return dense;
        }
        // A dense hole can cover a sparse index after the prefix grows.
        exotic.read(|slots| {
            if CHECK_ACCESSORS && slots.accessors.is_some() {
                return Value::hole();
            }
            if !dense.is_hole() {
                return dense;
            }
            slots
                .sparse_elements
                .as_ref()
                .and_then(|map| map.get(&idx))
                .copied()
                .unwrap_or_else(Value::hole)
        })
    })
}

/// Read element at `idx`. Out-of-range and array-hole slots both
/// return `undefined` per ECMA-262 §10.4.2 OrdinaryGet —
/// internal hole sentinel never escapes the array.
#[must_use]
#[inline]
pub fn get(arr: JsArray, heap: &otter_gc::GcHeap, idx: usize) -> Value {
    let value = indexed_slot::<false>(arr, heap, idx);
    if value.is_hole() {
        Value::undefined()
    } else {
        value
    }
}

/// Spec [HasProperty](https://tc39.es/ecma262/#sec-array-exotic-objects)
/// for array-indexed slots: a missing dense element (hole)
/// or an absent sparse entry returns `false`, even when the index
/// is below `length`. Returns `true` only when an explicit value
/// occupies the slot.
#[must_use]
#[inline]
pub fn has_own_element(arr: JsArray, heap: &otter_gc::GcHeap, idx: usize) -> bool {
    !indexed_slot::<false>(arr, heap, idx).is_hole()
}

/// Fast read for callback-heavy dense array algorithms.
///
/// Returns an own data element only when the array has no indexed accessors.
/// `None` means the caller must run the ordinary property path so holes,
/// accessors, inherited indices, and sparse misses stay observable.
#[must_use]
pub(crate) fn own_data_element_without_accessors(
    arr: JsArray,
    heap: &otter_gc::GcHeap,
    idx: usize,
) -> Option<Value> {
    let value = indexed_slot::<true>(arr, heap, idx);
    (!value.is_hole()).then_some(value)
}

/// Own dense data element of a plain array, when reading it is unobservable.
///
/// `Some` proves the array carries no exotic sidecar and no indexed accessor
/// and that `idx` holds a real element, so the value is the complete
/// `[[Get]]` answer: no hole can escape to the prototype chain and no getter
/// can run. `None` sends the caller to the ordinary property path.
#[must_use]
pub(crate) fn plain_dense_element(
    arr: JsArray,
    heap: &otter_gc::GcHeap,
    idx: usize,
) -> Option<Value> {
    heap.read_payload(arr, |body| body.plain_dense_element(heap, idx))
}

/// `HasProperty(arr, idx)` from a plain array's own storage, when that
/// settles it: `Some(true)` for a present element; `Some(false)` for a hole
/// or an index past the end when `no_inherited_indices` proves neither
/// %Array.prototype% nor %Object.prototype% holds an index. `None` leaves
/// the ordinary prototype walk authoritative.
#[must_use]
pub(crate) fn plain_dense_has(
    arr: JsArray,
    heap: &otter_gc::GcHeap,
    idx: usize,
    no_inherited_indices: bool,
) -> Option<bool> {
    heap.read_payload(arr, |body| {
        if !body.exotic.is_null() {
            return None;
        }
        // Packed slots are always present. Other representations need
        // only the bitmap bit or tagged sentinel, never a boxed number.
        let present = idx < body.dense_len()
            && (matches!(
                body.dense_kind(),
                DenseElementKind::PackedInt32 | DenseElementKind::PackedDouble
            ) || elements::read_slab(heap, body.slab, |slab| !slab.has_hole_in(idx, idx + 1)));
        (present || no_inherited_indices).then_some(present)
    })
}

/// The first index of a hole-free plain dense array whose element `matches`,
/// or `-1` when none does; `None` for exotic state, accessor elements, a
/// sparse tail or a hole, where a search would consult the prototype chain
/// or an inherited value.
pub(crate) fn plain_dense_position(
    arr: JsArray,
    heap: &otter_gc::GcHeap,
    mut matches: impl FnMut(&Value) -> bool,
) -> Option<i32> {
    heap.read_payload(arr, |body| {
        if !body.exotic.is_null() || body.length() != body.dense_len() {
            return None;
        }
        body.with_dense(heap, |slab| {
            let Some(slab) = slab else {
                return Some(-1);
            };
            for (index, element) in slab.iter().enumerate() {
                if element.is_hole() {
                    return None;
                }
                if matches(&element) {
                    return i32::try_from(index).ok();
                }
            }
            Some(-1)
        })
    })
}

/// Write element at `idx`, extending with the internal
/// hole sentinel when `idx > len` so absent slots remain
/// distinguishable from explicit `undefined` per ECMA-262 §10.4.2.
///
/// # Errors
///
/// Returns [`otter_gc::OutOfMemory`] if extending dense storage would
/// exceed the configured heap cap.
pub fn set(
    arr: JsArray,
    heap: &mut otter_gc::GcHeap,
    idx: usize,
    value: Value,
) -> Result<(), otter_gc::OutOfMemory> {
    set_index_value(arr, heap, idx, value, true, &mut |_| {})
}

/// Define an indexed data property after descriptor validation has
/// already approved the write.
pub(crate) fn define_index_value(
    arr: JsArray,
    heap: &mut otter_gc::GcHeap,
    idx: usize,
    value: Value,
) -> Result<(), otter_gc::OutOfMemory> {
    set_index_value(arr, heap, idx, value, false, &mut |_| {})
}

fn set_index_value(
    mut arr: JsArray,
    heap: &mut otter_gc::GcHeap,
    idx: usize,
    mut value: Value,
    enforce_writable: bool,
    external_visit: &mut PendingRoots<'_>,
) -> Result<(), otter_gc::OutOfMemory> {
    // Classify once while the shell and sidecar are pinned. Only a
    // non-extensible receiver needs an own-slot lookup for admission.
    enum Write {
        Reject,
        InPlace,
        Reserve,
        Sparse,
    }
    let target_len = idx.saturating_add(1);
    let action = heap.read_payload(arr, |body| {
        let sparse = body.beyond_dense_limit(idx);
        if body.exotic.is_null() {
            return if sparse {
                Write::Sparse
            } else if idx < body.dense_capacity() {
                Write::InPlace
            } else {
                Write::Reserve
            };
        }
        body.with_exotic(heap, |slots| {
            let slots = slots.expect("indexed sidecar");
            if enforce_writable && !slots.can_write(idx as u32) {
                return Write::Reject;
            }
            let stored_sparse = slots
                .sparse_elements
                .as_ref()
                .is_some_and(|map| map.contains_key(&idx));
            if !slots.integrity.extensible()
                && !stored_sparse
                && body.dense_value(heap, idx).is_none_or(Value::is_hole)
            {
                return Write::Reject;
            }
            if sparse || stored_sparse {
                Write::Sparse
            } else if idx < body.dense_capacity() {
                Write::InPlace
            } else {
                Write::Reserve
            }
        })
    });
    match action {
        Write::Reject => return Ok(()),
        Write::InPlace => {
            store_dense(heap, arr, value, idx, target_len);
            return Ok(());
        }
        Write::Reserve => {}
        Write::Sparse => {
            let mut roots = |visitor: &mut otter_gc::BodyTracer<'_>| {
                external_visit(visitor);
                value.trace_body(visitor);
            };
            let sidecar = ensure_exotic(&mut arr, heap, &mut roots)?;
            heap.store_with(sidecar, value, idx, |slots, value, idx| {
                slots
                    .sparse_elements
                    .get_or_insert_with(HashMap::new)
                    .insert(idx, value);
            });
            heap.edit_current(arr, target_len, |body, target_len| {
                body.set_length(body.length().max(target_len));
                body.mark_indexed_exotic();
            });
            return Ok(());
        }
    }
    // The reservation may trigger an emergency collection: `value` must be
    // traced through it or a moved heap object is written back stale.
    let preferred_kind = dense_kind_for_value(value);
    {
        let mut roots = |visitor: &mut otter_gc::BodyTracer<'_>| {
            external_visit(visitor);
            value.trace_body(visitor);
        };
        reserve_dense_capacity(&mut arr, heap, target_len, preferred_kind, &mut roots)?;
    }
    store_dense(heap, arr, value, idx, target_len);
    Ok(())
}

/// Write an indexed element, preserving caller roots during sparse or dense growth.
pub(crate) fn set_with_roots(
    arr: JsArray,
    heap: &mut otter_gc::GcHeap,
    idx: usize,
    value: Value,
    external_visit: &mut PendingRoots<'_>,
) -> Result<(), otter_gc::OutOfMemory> {
    set_index_value(arr, heap, idx, value, true, external_visit)
}

pub(crate) const MAX_DENSE_INDEX: usize = 1 << 20;
const MAX_DENSE_GAP: usize = 1024;

/// Return whether a dense bulk fill can bypass generic `[[Set]]`.
///
/// Callers must still prove the prototype chain has no indexed
/// properties in the target range. This helper only checks receiver
/// state that would make direct data writes observably different from
/// ordinary array assignment, including whether extending the live length
/// is allowed. A read-only length still permits writes below that length.
#[must_use]
pub(crate) fn can_fast_fill_dense_range(
    arr: JsArray,
    heap: &otter_gc::GcHeap,
    start: usize,
    end: usize,
) -> bool {
    if start >= end {
        return true;
    }
    heap.read_payload(arr, |body| {
        let gap = start.saturating_sub(body.dense_len());
        if end > MAX_DENSE_INDEX || (gap > MAX_DENSE_GAP && gap > end - start) {
            return false;
        }
        body.with_exotic(heap, |slots| {
            slots.is_none_or(|slots| {
                let in_range = |key: &u32| (start..end).contains(&(*key as usize));
                slots.integrity.extensible()
                    && slots.prototype_override.is_hole()
                    && (end <= body.length() || !slots.length_nonwritable)
                    && !slots
                        .accessors
                        .as_ref()
                        .is_some_and(|m| m.keys().any(&in_range))
                    && !slots
                        .property_flags
                        .as_ref()
                        .is_some_and(|m| m.keys().any(in_range))
            })
        })
    })
}

/// Fill a proven-plain dense array range with one data value.
///
/// The caller owns the spec checks; this function performs only the
/// rooted reservation and contiguous writes.
pub(crate) fn fill_dense_range_with_roots(
    mut arr: JsArray,
    heap: &mut otter_gc::GcHeap,
    start: usize,
    end: usize,
    mut value: Value,
    external_visit: &mut PendingRoots<'_>,
) -> Result<(), otter_gc::OutOfMemory> {
    if start >= end {
        return Ok(());
    }
    let kind = if value.is_hole() {
        heap.read_payload(arr, |body| body.dense_kind().with_holes())
    } else {
        dense_kind_for_value(value)
    };
    let new_slab =
        if start == 0 && !value.is_hole() && heap.read_payload(arr, |body| body.slab.is_null()) {
            let value_slot = std::cell::Cell::from_mut(&mut value);
            let mut roots = |visitor: &mut otter_gc::BodyTracer<'_>| {
                external_visit(visitor);
                visitor.handle(&mut arr);
                Value::trace_body_cell(value_slot, visitor);
            };
            Some(elements::alloc_initialized_slab(
                heap,
                end,
                kind,
                otter_gc::SitePlacement::Young(0),
                &mut roots,
                elements::SlabInit::Repeated(value_slot),
            )?)
        } else {
            let mut reserve_roots = |visitor: &mut otter_gc::BodyTracer<'_>| {
                external_visit(visitor);
                value.trace_body(visitor);
            };
            reserve_dense_capacity(&mut arr, heap, end, kind, &mut reserve_roots)?;
            None
        };
    edit_existing_exotic(arr, heap, (start, end), |slots, (start, end)| {
        retain_entries(&mut slots.sparse_elements, |index| {
            !(start..end).contains(index)
        });
    });
    if let Some(slab) = new_slab {
        let layout = DenseLayout::read(heap, slab);
        heap.store_with(arr, slab, (end, layout), |body, slab, (end, layout)| {
            body.install_slab(slab, layout);
            body.set_length(body.length().max(end));
        });
    } else {
        store_dense(heap, arr, value, start, end);
    }
    Ok(())
}

/// Push to the tail. Returns the new length.
///
/// # Errors
///
/// Returns [`otter_gc::OutOfMemory`] if growing dense storage would
/// exceed the configured heap cap.
pub fn push(
    arr: JsArray,
    heap: &mut otter_gc::GcHeap,
    value: Value,
) -> Result<usize, otter_gc::OutOfMemory> {
    push_with_reserve(arr, heap, value, 0)
}

/// Append with a capacity hint. The reservation owns both pending roots;
/// callers reload their own handles from their scope after the operation.
pub(crate) fn push_with_reserve(
    arr: JsArray,
    heap: &mut otter_gc::GcHeap,
    value: Value,
    reserve_hint: usize,
) -> Result<usize, otter_gc::OutOfMemory> {
    if reserve_hint == 0
        && let Some(len) = dense_push::try_push_without_collection(arr, heap, value)
    {
        return Ok(len);
    }
    reserve_and_push(arr, heap, value, reserve_hint)
}

/// Commit a hinted append or a declined dense append. The caller has
/// published its frame. Reservation traces both operands across growth.
pub(crate) fn reserve_and_push(
    mut arr: JsArray,
    heap: &mut otter_gc::GcHeap,
    mut value: Value,
    reserve_hint: usize,
) -> Result<usize, otter_gc::OutOfMemory> {
    let target_len = len(arr, heap).saturating_add(1);
    {
        let kind = dense_kind_for_value(value);
        let mut reserve_roots = |visitor: &mut otter_gc::BodyTracer<'_>| {
            value.trace_body(visitor);
        };
        reserve_dense_capacity(
            &mut arr,
            heap,
            target_len.max(reserve_hint),
            kind,
            &mut reserve_roots,
        )?;
    }
    store_dense(heap, arr, value, target_len - 1, target_len);
    Ok(target_len)
}

/// Apply the array's logical length. Shrinking drops own dense and sparse
/// slots beyond the new end. Growth publishes only the length, so the
/// new tail stays absent until indexed writes populate it.
///
/// # See also
/// - <https://tc39.es/ecma262/#sec-arraysetlength>
pub fn set_length(
    arr: JsArray,
    heap: &mut otter_gc::GcHeap,
    new_len: usize,
) -> Result<(), otter_gc::OutOfMemory> {
    let cur = len(arr, heap);
    if cur == new_len {
        return Ok(());
    }
    if new_len < cur {
        ensure_private_elements(arr, heap)?;
        truncate_array_to(arr, heap, new_len);
        return Ok(());
    }
    heap.edit_current(arr, new_len, ArrayBody::set_length);
    Ok(())
}

/// Shrink `length` through ArraySetLength deletion semantics.
///
/// Returns `false` when a non-configurable indexed property blocks
/// deletion. In that case all higher configurable elements have been
/// removed and `length` is left at the blocked index + 1, matching
/// §10.4.2.4 step 17.
pub(crate) fn set_length_checked(
    arr: JsArray,
    heap: &mut otter_gc::GcHeap,
    new_len: usize,
) -> Result<bool, otter_gc::OutOfMemory> {
    let cur = len(arr, heap);
    if new_len >= cur {
        set_length(arr, heap, new_len)?;
        return Ok(true);
    }
    let blocker = heap.read_payload(arr, |body| {
        body.with_exotic(heap, |slots| {
            slots?.highest_blocker(body, heap, new_len..cur)
        })
    });
    let end = blocker.map_or(new_len, |idx| idx + 1);
    if end < cur {
        ensure_private_elements(arr, heap)?;
        truncate_array_to(arr, heap, end);
    }
    Ok(blocker.is_none())
}

#[must_use]
pub(crate) fn length_flags(arr: JsArray, heap: &GcHeap) -> PropertyFlags {
    heap.read_payload(arr, |body| {
        PropertyFlags::new(
            body.with_exotic(heap, |slots| slots.is_none_or(|e| !e.length_nonwritable)),
            false,
            false,
        )
    })
}

#[must_use]
pub(crate) fn length_writable(arr: JsArray, heap: &otter_gc::GcHeap) -> bool {
    length_flags(arr, heap).writable()
}

pub(crate) fn set_length_writable(
    mut arr: JsArray,
    heap: &mut GcHeap,
    writable: bool,
) -> Result<(), otter_gc::OutOfMemory> {
    if length_writable(arr, heap) == writable {
        return Ok(());
    }
    let sidecar = ensure_exotic(&mut arr, heap, &mut |_| {})?;
    heap.edit_current(sidecar, writable, |slots, writable| {
        slots.length_nonwritable = !writable
    });
    Ok(())
}

fn truncate_array_to(arr: JsArray, heap: &mut GcHeap, len: usize) {
    edit_existing_exotic(arr, heap, len, |slots, len| {
        retain_entries(&mut slots.sparse_elements, |idx| *idx < len);
        retain_entries(&mut slots.accessors, |idx| (*idx as usize) < len);
        retain_entries(&mut slots.property_flags, |idx| (*idx as usize) < len);
    });
    let (slab, current) = heap.read_payload(arr, |body| (body.slab, body.dense_len()));
    let kind = (len < current).then(|| {
        heap.install_words(slab, (), len, |body, words, (), len| {
            elements::SlabMut::new(body, words).truncate(len);
            body.kind()
        })
    });
    heap.edit_current(arr, (len, kind), |body, (len, kind)| {
        body.set_length(len);
        if let Some(kind) = kind {
            body.dense_len.set(len as u32);
            body.dense_kind.set(kind as u8);
        }
    });
}

/// Remove the head element of a fully dense array, sliding the rest down.
///
/// Callers must have established that the array is dense over its whole
/// logical length (`dense_shift_applies`); the head is removed from the
/// element buffer directly, so no per-index `[[Set]]` / `[[Delete]]` protocol
/// runs. Never allocates: the buffer only shrinks.
#[must_use]
pub(crate) fn dense_shift(arr: JsArray, heap: &mut otter_gc::GcHeap) -> Value {
    ensure_private_elements(arr, heap).expect("copying shared array elements");
    if let Some(head) = crate::heap_read::trim_dense_head(heap, arr) {
        return head;
    }
    let (slab, len) = heap.read_payload(arr, |body| {
        debug_assert!(body.exotic.is_null(), "dense shift over an exotic array");
        (body.slab, body.dense_len())
    });
    if len == 0 {
        return Value::undefined();
    }
    remove_dense_end::<true>(arr, heap, slab, len)
}

/// Both ends of a plain array use the same exclusive slab edit. Only
/// removing the first slot requires a move. Truncation can repack a
/// numeric slab but never changes the data base, capacity or own guard.
#[inline]
fn remove_dense_end<const FRONT: bool>(
    arr: JsArray,
    heap: &mut GcHeap,
    slab: elements::ElementSlabHandle,
    len: usize,
) -> Value {
    let last = len - 1;
    let (value, kind) = heap.install_words(slab, (), last, |body, words, (), last| {
        let mut slab = elements::SlabMut::new(body, words);
        let value = slab
            .get(if FRONT { 0 } else { last })
            .expect("live dense slot");
        if FRONT {
            slab.move_within(1, 0, last);
        }
        slab.truncate(last);
        (value, slab.kind())
    });
    heap.edit_current(arr, (last, kind), |body, (last, kind)| {
        body.dense_len.set(last as u32);
        body.set_length(last);
        body.dense_kind.set(kind as u8);
    });
    if value.is_hole() {
        Value::undefined()
    } else {
        value
    }
}

/// A private tagged slab has no external observers. Admit only a live
/// first word and repair the shell before the next safepoint.
#[inline]
pub(crate) fn trim_dense_head()
-> otter_gc::raw::TrimHead<ArrayBody, elements::ElementSlabBody, Value> {
    otter_gc::raw::TrimHead {
        field: otter_gc::gc_field!(ArrayBody, slab),
        admit: |pin| {
            elements::SlabRead::with_pin(pin, |slab| {
                if slab.is_shared() || slab.kind() != DenseElementKind::Tagged {
                    return None;
                }
                let head = slab.get(0)?;
                Some(if head.is_hole() {
                    Value::undefined()
                } else {
                    head
                })
            })
        },
        repair: elements::ElementSlabBody::drop_trimmed_head,
        refresh: |owner, slab| {
            owner.publish_layout(DenseLayout::from_slab(slab));
            owner.set_length(slab.len());
        },
    }
}

/// Prepend to a proven dense receiver with one reservation and one move.
/// The caller lends exclusive pending values; reservation may relocate them.
pub(crate) fn dense_unshift(
    mut arr: JsArray,
    heap: &mut otter_gc::GcHeap,
    values: &mut [Value],
) -> Result<usize, otter_gc::OutOfMemory> {
    let len = len(arr, heap);
    if values.is_empty() {
        return Ok(len);
    }
    let count = values.len();
    let target_len = len + count;
    let kind = reserve_dense_values(&mut arr, heap, target_len, values)?;
    let slab = heap.read_payload(arr, |body| {
        debug_assert!(body.exotic.is_null() && body.dense_len() == len);
        body.slab
    });
    let kind = heap.install_words(slab, &*values, kind, |body, words, values, kind| {
        elements::SlabMut::new(body, words).splice(0, 0, values, kind)
    });
    heap.edit_current(arr, (target_len, kind), |body, (target_len, kind)| {
        body.set_length(target_len);
        body.dense_len.set(target_len as u32);
        body.dense_kind.set(kind as u8);
    });
    Ok(target_len)
}

/// `true` when the array is dense over its whole logical length with no hole
/// sentinel — the precondition that makes [`dense_shift`] /
/// [`dense_unshift`] observationally identical to the spec loop.
///
/// A hole would make the spec's per-index `Get` read an inherited value off the
/// prototype chain, and a sparse tail would leave indices the element buffer
/// does not cover, so both keep the generic path.
#[must_use]
pub(crate) fn is_fully_dense(arr: JsArray, heap: &otter_gc::GcHeap) -> bool {
    heap.read_payload(arr, |body| {
        body.exotic.is_null()
            && body.length() == body.dense_len()
            && match body.dense_kind() {
                DenseElementKind::Empty
                | DenseElementKind::PackedInt32
                | DenseElementKind::PackedDouble => true,
                DenseElementKind::HoleyInt32 | DenseElementKind::HoleyDouble => false,
                DenseElementKind::Tagged => body.with_dense(heap, |slab| {
                    slab.is_none_or(|slab| !slab.has_hole_in(0, slab.len()))
                }),
            }
    })
}

/// `true` when the array's dense storage covers its whole logical length
/// and it has no rare indexed state, holes allowed. While no prototype holds
/// an indexed property a hole reads `undefined` and moving it keeps it a
/// hole, so the dense shift and unshift are then the spec loop without
/// [`is_fully_dense`]'s scan.
#[must_use]
pub(crate) fn is_dense_over_length(arr: JsArray, heap: &otter_gc::GcHeap) -> bool {
    heap.read_payload(arr, |body| {
        body.exotic.is_null() && body.length() == body.dense_len()
    })
}

/// Pop from the tail. Returns `undefined` for an empty array
/// and for slots that hold the internal hole sentinel.
#[must_use]
pub fn pop(arr: JsArray, heap: &mut otter_gc::GcHeap) -> Value {
    if let Some((slab, len)) = heap.read_payload(arr, |body| {
        let len = body.length();
        (len != 0
            && len == body.dense_len()
            && len <= body.dense_capacity()
            && body.exotic.is_null())
        .then_some((body.slab, len))
    }) {
        return remove_dense_end::<false>(arr, heap, slab, len);
    }
    ensure_private_elements(arr, heap).expect("copying shared array elements");
    let Some(idx) = len(arr, heap).checked_sub(1) else {
        return Value::undefined();
    };
    let value = get(arr, heap, idx);
    truncate_array_to(arr, heap, idx);
    value
}

/// §10.1.4 `[[PreventExtensions]]` on the array exotic. Flips the
/// `[[Extensible]]` slot to `false`. Idempotent.
pub fn prevent_extensions(
    arr: JsArray,
    heap: &mut otter_gc::GcHeap,
) -> Result<(), otter_gc::OutOfMemory> {
    let mut arr = arr;
    let sidecar = ensure_exotic(&mut arr, heap, &mut |_| {})?;
    heap.edit_current(sidecar, (), |slots, ()| {
        slots.integrity = slots.integrity.max(IndexedIntegrity::NonExtensible)
    });
    heap.read_payload(arr, ArrayBody::mark_indexed_exotic);
    Ok(())
}

/// §10.1.3 `[[IsExtensible]]` on the array exotic.
#[must_use]
pub fn is_extensible(arr: JsArray, heap: &otter_gc::GcHeap) -> bool {
    heap.read_payload(arr, |body| {
        body.with_exotic(heap, |slots| slots.is_none_or(|e| e.integrity.extensible()))
    })
}

/// Resolve the attributes of a present index, including array-wide restrictions.
#[must_use]
pub(crate) fn get_index_flags(
    arr: JsArray,
    heap: &otter_gc::GcHeap,
    key: u32,
) -> Option<PropertyFlags> {
    heap.read_payload(arr, |body| {
        body.with_exotic(heap, |slots| {
            let slots = slots?;
            if slots.integrity.sealed() && !slots.present(body, heap, key) {
                return None;
            }
            slots.index_flags(key)
        })
    })
}

/// Store explicit descriptor attributes for an own index.
pub(crate) fn set_index_flags(
    arr: JsArray,
    heap: &mut otter_gc::GcHeap,
    key: u32,
    flags: PropertyFlags,
) -> Result<(), otter_gc::OutOfMemory> {
    let mut arr = arr;
    let sidecar = ensure_exotic(&mut arr, heap, &mut |_| {})?;
    heap.edit_current(sidecar, (key, flags), |slots, (key, flags)| {
        slots.store_index_flags(key, flags);
    });
    heap.read_payload(arr, ArrayBody::mark_indexed_exotic);
    Ok(())
}

/// Drop explicit indexed attributes, so
/// it reads back with the attributes its kind implies when absent. Never
/// creates the exotic sidecar.
pub(crate) fn clear_index_flags(arr: JsArray, heap: &mut otter_gc::GcHeap, key: u32) {
    edit_existing_exotic(arr, heap, key, |slots, key| {
        remove_entry(&mut slots.property_flags, key);
    });
}

/// Whether any own indexed accessor needs protocol dispatch.
#[must_use]
pub fn has_index_accessors(arr: JsArray, heap: &otter_gc::GcHeap) -> bool {
    heap.read_payload(arr, |body| {
        body.with_exotic(heap, |slots| slots.is_some_and(|s| s.accessors.is_some()))
    })
}

/// Look up an accessor descriptor previously installed via
/// [`set_index_accessor`]. Returns `Some((getter, setter))` when an entry
/// exists; either slot may be `None`.
#[must_use]
pub fn get_index_accessor(
    arr: JsArray,
    heap: &otter_gc::GcHeap,
    key: u32,
) -> Option<(Option<Value>, Option<Value>)> {
    heap.read_payload(arr, |body| {
        body.with_exotic(heap, |slots| slots?.accessors.as_ref()?.get(&key).copied())
    })
}

/// Install an indexed accessor, clearing the underlying own data slot.
pub(crate) fn set_index_accessor(
    mut arr: JsArray,
    heap: &mut GcHeap,
    index: u32,
    mut getter: Option<Value>,
    mut setter: Option<Value>,
) -> Result<(), otter_gc::OutOfMemory> {
    let mut roots = |visitor: &mut otter_gc::BodyTracer<'_>| {
        if let Some(value) = &mut getter {
            value.trace_body(visitor);
        }
        if let Some(value) = &mut setter {
            value.trace_body(visitor);
        }
    };
    let sidecar = ensure_exotic(&mut arr, heap, &mut roots)?;
    ensure_private_elements(arr, heap)?;
    let idx = index as usize;
    heap.store_with(
        sidecar,
        (getter, setter),
        index,
        |slots, (getter, setter), index| {
            let idx = index as usize;
            slots
                .accessors
                .get_or_insert_with(HashMap::new)
                .insert(index, (getter, setter));
            remove_entry(&mut slots.sparse_elements, idx);
        },
    );
    clear_dense_slot(arr, heap, idx);
    heap.read_payload(arr, ArrayBody::mark_indexed_exotic);
    Ok(())
}

/// Remove an indexed accessor without creating rare state.
pub(crate) fn delete_index_accessor(arr: JsArray, heap: &mut GcHeap, index: u32) -> bool {
    edit_existing_exotic(arr, heap, index, |slots, index| {
        remove_entry(&mut slots.accessors, index)
    })
}

/// Delete an own index after proving its descriptor configurable.
pub(crate) fn delete_index_property(arr: JsArray, heap: &mut GcHeap, index: u32) -> bool {
    if !can_delete_index_property(arr, heap, index) {
        return false;
    }
    ensure_private_elements(arr, heap).expect("copying shared array elements");
    let idx = index as usize;
    edit_existing_exotic(arr, heap, index, |slots, index| {
        let idx = index as usize;
        remove_entry(&mut slots.sparse_elements, idx);
        remove_entry(&mut slots.accessors, index);
        remove_entry(&mut slots.property_flags, index);
    });
    clear_dense_slot(arr, heap, idx);
    true
}

fn can_delete_index_property(arr: JsArray, heap: &GcHeap, key: u32) -> bool {
    get_index_flags(arr, heap, key).is_none_or(|flags| flags.configurable())
}

/// Read code units from an ordinary live packed Int32 range without allocating.
pub(crate) fn copy_packed_code_units(
    array: JsArray,
    heap: &otter_gc::GcHeap,
    first: usize,
    output: &mut [u16],
) -> bool {
    heap.read_payload(array, |body| {
        body.dense_own_guard.get() & DENSE_OWN_GUARD_EXOTIC == 0
            && body.with_dense(heap, |slab| {
                slab.is_some_and(|slab| slab.copy_packed_code_units(first, output))
            })
    })
}

/// Read-only access to dense elements for call sites that need to
/// derive an aggregate result without exposing the body borrow.
pub(crate) fn with_elements<R>(
    arr: JsArray,
    heap: &otter_gc::GcHeap,
    f: impl FnOnce(&elements::SlabRead<'_>) -> R,
) -> R {
    heap.read_payload(arr, |body| {
        body.with_dense(heap, |slab| f(slab.unwrap_or(&elements::SlabRead::EMPTY)))
    })
}

/// Map the materialized dense prefix in index order without running guest
/// code or exposing the slab. Holes are reported as undefined. Diagnostic
/// readers must not walk an untrusted sparse length or invoke accessors.
pub fn map_dense_elements<R>(
    arr: JsArray,
    heap: &GcHeap,
    mut map: impl FnMut(Value) -> R,
) -> Vec<R> {
    with_elements(arr, heap, |elements| {
        elements
            .iter()
            .map(|value| {
                map(if value.is_hole() {
                    Value::undefined()
                } else {
                    value
                })
            })
            .collect()
    })
}

/// Feed a plain array's elements, in order, to `f`.
///
/// `None` when the array has exotic state, an indexed accessor, a hole, or
/// a length past its dense prefix: then reading `length` and every index is
/// not the whole `CreateListFromArrayLike` answer.
pub(crate) fn with_plain_dense_values<R>(
    arr: JsArray,
    heap: &otter_gc::GcHeap,
    f: impl FnOnce(&mut dyn Iterator<Item = Value>) -> R,
) -> Option<R> {
    with_plain_dense_range(arr, heap, |length| 0..length, f)
}

/// [`with_plain_dense_values`] of the elements in the index range `range`
/// picks for the array's length: a hole outside that range does not matter,
/// so a read of a few elements costs only those. The range is clamped to the
/// length.
pub(crate) fn with_plain_dense_range<R>(
    arr: JsArray,
    heap: &otter_gc::GcHeap,
    range: impl FnOnce(usize) -> std::ops::Range<usize>,
    f: impl FnOnce(&mut dyn Iterator<Item = Value>) -> R,
) -> Option<R> {
    heap.read_payload(arr, |body| {
        let count = body.dense_len();
        if !body.exotic.is_null() || body.length() != count {
            return None;
        }
        let range = range(count);
        let range = range.start.min(count)..range.end.min(count).max(range.start.min(count));
        body.with_dense(heap, |slab| {
            let Some(slab) = slab else {
                return (count == 0).then(|| f(&mut std::iter::empty()));
            };
            Some(f(&mut slab.present_values(range)?))
        })
    })
}

/// `Array.prototype.indexOf` of the value `matcher` stands for, from index
/// `from`, over a plain array with no hole from there to the match: the
/// first matching index, or `Some(None)` when none matches. `None` leaves the
/// search to its specification steps (any other array, or a hole read).
pub(crate) fn plain_dense_index_of(
    arr: JsArray,
    heap: &otter_gc::GcHeap,
    matcher: &crate::abstract_ops::StrictMatcher,
    from: usize,
) -> Option<Option<usize>> {
    heap.read_payload(arr, |body| {
        let count = body.dense_len();
        if !body.exotic.is_null() || body.length() != count {
            return None;
        }
        body.with_dense(heap, |slab| {
            let Some(slab) = slab else {
                return (count == 0).then_some(None);
            };
            if slab.len() != count {
                return None;
            }
            let from = from.min(count);
            matcher
                .scan(slab.iter().skip(from), heap)
                .ok()
                .map(|found| found.map(|offset| from + offset))
        })
    })
}

/// Clone a proven plain dense prefix for builtin fast paths.
///
/// Returns `None` if any observable array exotic state, sparse storage,
/// length/dense mismatch, or hole would make a raw element walk differ from
/// ordinary `HasProperty` / `Get` semantics.
pub(crate) fn plain_dense_prefix_values(
    arr: JsArray,
    heap: &otter_gc::GcHeap,
    len: usize,
) -> Option<Vec<Value>> {
    heap.read_payload(arr, |body| {
        if !body.exotic.is_null() || body.length() != len || body.dense_len() < len {
            return None;
        }
        body.with_dense(heap, |slab| {
            let Some(slab) = slab else {
                return (len == 0).then(Vec::new);
            };
            Some(slab.present_values(0..len)?.collect())
        })
    })
}

/// Append `arr`'s elements to `out` when it is a plain dense array (no
/// sidecar, no holes, length equal to its dense prefix): exactly what
/// CreateListFromArrayLike or IteratorToList over it would read. `false`
/// leaves `out` untouched.
pub(crate) fn copy_plain_dense(
    arr: JsArray,
    heap: &otter_gc::GcHeap,
    out: &mut smallvec::SmallVec<[Value; 8]>,
) -> bool {
    heap.read_payload(arr, |body| {
        let len = body.dense_len();
        if !body.exotic.is_null() || body.length() != len {
            return false;
        }
        body.with_dense(heap, |slab| {
            let Some(slab) = slab else {
                return len == 0;
            };
            let Some(values) = slab.present_values(0..len) else {
                return false;
            };
            out.extend(values);
            true
        })
    })
}

/// Write a caller-proven plain dense range with per-element values.
///
/// The caller owns the same spec checks as [`fill_dense_range_with_roots`].
pub(crate) fn write_dense_range(
    mut arr: JsArray,
    heap: &mut otter_gc::GcHeap,
    start: usize,
    values: &mut [Value],
) -> Result<JsArray, otter_gc::OutOfMemory> {
    if values.is_empty() {
        return Ok(arr);
    }
    let end = start.saturating_add(values.len());
    reserve_dense_values(&mut arr, heap, end, values)?;
    store_dense(heap, arr, &*values, start, end);
    Ok(arr)
}

/// Identity comparison.
#[must_use]
pub fn ptr_eq(a: JsArray, b: JsArray) -> bool {
    a == b
}

/// Convert a numeric computed-property key to an Array index.
///
/// ECMA-262 array indices are uint32 values except `2^32 - 1`.
/// The VM's small-integer fast path only covers `i32`, so this helper
/// accepts integral `Double` values as well.
#[must_use]
#[inline]
pub fn index_from_number(n: NumberValue) -> Option<usize> {
    let raw = match n {
        NumberValue::Smi(index) => return usize::try_from(index).ok(),
        NumberValue::Double(raw) => raw,
    };
    // Saturation cannot create a valid key: the round trip excludes NaN,
    // fractions, negative values and infinities while admitting signed zero.
    let index = raw as u32;
    (index != u32::MAX && f64::from(index) == raw).then_some(index as usize)
}

/// Stable identity token for legacy address-keyed tables.
#[must_use]
pub fn identity_addr(arr: JsArray) -> *const () {
    (arr.offset() as usize) as *const ()
}

impl crate::heap_read::RootData for DenseElementKind {}
impl crate::heap_read::RootData for PropertyFlags {}

use dense_push::store_dense;

/// Clear only the dense word. The sidecar edit owns guard publication.
fn clear_dense_slot(arr: JsArray, heap: &mut GcHeap, index: usize) {
    let slab = heap.read_payload(arr, |body| (index < body.dense_len()).then_some(body.slab));
    if let Some(slab) = slab {
        let kind = heap.install_words(slab, (), index, |body, words, (), index| {
            elements::SlabMut::new(body, words).set(index, Value::hole())
        });
        heap.read_payload(arr, |body| body.dense_kind.set(kind as u8));
    }
}

/// Reserve once while forwarding the actual pending words, not copies.
fn reserve_dense_values(
    arr: &mut JsArray,
    heap: &mut GcHeap,
    end: usize,
    values: &mut [Value],
) -> Result<DenseElementKind, otter_gc::OutOfMemory> {
    let kind = initial_dense_kind(values);
    reserve_dense_capacity(arr, heap, end, kind, &mut |visitor| {
        for value in values.iter_mut() {
            value.trace_body(visitor);
        }
    })?;
    Ok(kind)
}

/// Reserve some space beyond the requested size so consecutive inserts
/// pay for reallocation logarithmically.
fn dense_growth_capacity(current: usize, target: usize) -> usize {
    target.max(current.saturating_add(current / 2).saturating_add(16))
}

/// Make room for `target_len` dense elements. The current private slab can
/// grow in place at the young LAB cursor, otherwise reserve a rooted copy.
///
/// Growth is the array's one allocation point on the element-store path
/// and is deliberately separate from the store: a store runs inside a
/// payload borrow with no heap available, and allocating there could move
/// the array being written. So callers reserve first — which roots the
/// array across the allocation — and then mutate.
///
/// Capacity grows geometrically. An already declared length can bound the
/// slack when it still leaves enough room for amortized growth. A presized
/// numeric array starts with Double storage on the first indexed write,
/// keeping the layout stable when later writes mix integer and fractional
/// Numbers.
fn reserve_dense_capacity(
    arr: &mut JsArray,
    heap: &mut otter_gc::GcHeap,
    target_len: usize,
    preferred_kind: DenseElementKind,
    external_visit: &mut PendingRoots<'_>,
) -> Result<(), otter_gc::OutOfMemory> {
    let (current_capacity, length, current_kind, source_slab, live) =
        heap.read_payload(*arr, |body| {
            (
                body.dense_capacity(),
                body.length(),
                body.dense_kind(),
                body.slab,
                body.dense_len(),
            )
        });
    if target_len <= current_capacity {
        return Ok(());
    }
    let required = target_len.max(live);
    let mut grown = dense_growth_capacity(current_capacity, required);
    let minimum_growth = current_capacity.saturating_add((current_capacity / 8).max(16));
    if length >= required.max(minimum_growth) {
        grown = grown.min(length);
    }
    let current_kind = if source_slab.is_null() && length != 0 {
        DenseElementKind::PackedDouble
    } else {
        current_kind
    };
    let target_kind = current_kind.join(preferred_kind);
    debug_assert_ne!(target_kind, DenseElementKind::Empty);
    if current_kind == target_kind
        && elements::try_extend_young_slab(heap, source_slab, grown, target_kind)
    {
        heap.read_payload(*arr, |body| body.dense_cap.set(grown as u32));
        return Ok(());
    }

    let scope = otter_gc::HandleScope::new(heap.handle_stack());
    let source = (!source_slab.is_null()).then(|| scope.local(source_slab, heap));
    let slab = elements::alloc_initialized_slab(
        heap,
        grown,
        target_kind,
        otter_gc::SitePlacement::Young(0),
        &mut |visitor| {
            external_visit(visitor);
            visitor.handle(arr);
        },
        elements::SlabInit::Prefix(source.clone()),
    )?;
    if target_len <= length
        && let Some(source) = source
    {
        source.read(heap, |body| {
            if body.is_shared() {
                body.note_private_copy();
            }
        });
    }
    replace_slab(heap, *arr, slab);
    Ok(())
}

/// Give `arr` private dense storage before an in-place write when it still
/// shares a literal site's boilerplate slab. Never collects: the caller's
/// handles stay valid.
///
/// # Errors
///
/// Returns [`otter_gc::OutOfMemory`] when no page can hold the copy.
pub(crate) fn ensure_private_elements(
    arr: JsArray,
    heap: &mut otter_gc::GcHeap,
) -> Result<(), otter_gc::OutOfMemory> {
    let Some(slab) = heap.read_payload(arr, |body| body.shared_slab().then_some(body.slab)) else {
        return Ok(());
    };
    detach_elements(arr, heap, slab)?;
    Ok(())
}

fn detach_elements(
    arr: JsArray,
    heap: &mut GcHeap,
    slab: elements::ElementSlabHandle,
) -> Result<elements::ElementSlabHandle, otter_gc::OutOfMemory> {
    let copy = elements::copy_private_no_collect(heap, slab, true)?.expect("required copy");
    heap.read_payload(slab, elements::ElementSlabBody::note_private_copy);
    replace_slab(heap, arr, copy);
    Ok(copy)
}

/// Whether `arr` still shares a literal site's boilerplate slab.
#[must_use]
pub(crate) fn has_shared_elements(arr: JsArray, heap: &otter_gc::GcHeap) -> bool {
    heap.read_payload(arr, ArrayBody::shared_slab)
}

/// Allocate over the old boilerplate. Frequently written short numeric
/// literals can take a private young slab while the nursery has room.
///
/// # Errors
///
/// Returns [`otter_gc::OutOfMemory`] when the shell cannot be allocated.
pub(crate) fn from_shared_slab(
    heap: &mut otter_gc::GcHeap,
    slab: elements::ElementSlabHandle,
    placement: otter_gc::SitePlacement,
    external_visit: &mut PendingRoots<'_>,
) -> Result<JsArray, otter_gc::OutOfMemory> {
    let body = shared_literal_body(heap, slab);
    let array = alloc_body_with_adopted_elements(heap, body, placement, external_visit)?;
    finish_shared_literal(heap, array, slab, placement);
    Ok(array)
}

/// Place a cached boilerplate shell in the default realm. No sampling or
/// private copy is attempted until this instruction owns a complete shell.
pub(crate) fn try_place_shared_literal(
    heap: &mut GcHeap,
    slab: elements::ElementSlabHandle,
    placement: otter_gc::SitePlacement,
) -> Option<JsArray> {
    let body = shared_literal_body(heap, slab);
    let array = heap.try_alloc_no_collect_or_return(body, placement).ok()?;
    finish_shared_literal(heap, array, slab, placement);
    Some(array)
}

fn shared_literal_body(heap: &GcHeap, slab: elements::ElementSlabHandle) -> ArrayBody {
    let mut body = ArrayBody::default();
    body.adopt_slab(slab, heap);
    debug_assert!(body.shared_slab());
    body.set_length(body.dense_len());
    body
}

fn finish_shared_literal(
    heap: &mut GcHeap,
    array: JsArray,
    slab: elements::ElementSlabHandle,
    placement: otter_gc::SitePlacement,
) {
    if heap.marking().is_marking() {
        heap.record_write(array, &slab);
    }
    // Copying is speculative. A failed nursery reservation leaves the
    // shared owner intact for the required copy on its first mutation.
    if heap.read_payload(slab, elements::ElementSlabBody::sample_shell)
        && matches!(placement, otter_gc::SitePlacement::Young(_))
        && let Ok(Some(copy)) = elements::copy_private_no_collect(heap, slab, false)
    {
        replace_slab(heap, array, copy);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fresh_heap() -> otter_gc::GcHeap {
        otter_gc::GcHeap::new().expect("gc heap")
    }

    #[test]
    fn literal_constructor() {
        let mut heap = fresh_heap();
        let a = from_elements_old_for_fixture(
            &mut heap,
            [Value::boolean(true), Value::null(), Value::boolean(false)],
        )
        .unwrap();
        assert_eq!(len(a, &heap), 3);
        assert_eq!(get(a, &heap, 0), Value::boolean(true));
        assert_eq!(get(a, &heap, 1), Value::null());
        assert_eq!(get(a, &heap, 2), Value::boolean(false));
    }

    #[test]
    fn growing_past_sparse_storage_keeps_own_values_visible_in_dense_holes() {
        use otter_gc::raw::LocalTransfer as _;
        let mut heap = fresh_heap();
        let scope = otter_gc::HandleScope::new(heap.handle_stack());
        let owner = scope.local(alloc_array_old_for_fixture(&mut heap).unwrap(), &heap);
        let key = MAX_DENSE_GAP + 10;
        for (idx, value) in [(key, 42), (MAX_DENSE_GAP, 1), (key + 1, 2)] {
            set(
                owner.for_store(&heap),
                &mut heap,
                idx,
                Value::number_i32(value),
            )
            .unwrap();
        }
        let array = owner.for_store(&heap);
        assert!(has_own_element(array, &heap, key));
        assert_eq!(get(array, &heap, key).as_i32(), Some(42));
        assert_eq!(
            own_data_element_without_accessors(array, &heap, key),
            Some(Value::number_i32(42))
        );
        assert!(!has_own_element(array, &heap, key - 1));
        assert_eq!(pop(array, &mut heap).as_i32(), Some(2));
        assert_eq!(pop(array, &mut heap).as_i32(), Some(42));
        assert!(!has_own_element(array, &heap, key));
        assert!(owner.read(&heap, |body| body.element_cache_is_current(&heap)));
    }

    #[test]
    fn from_vec_with_roots_adopts_dense_elements() {
        let mut heap = fresh_heap();
        let mut external_visit = |_visitor: &mut otter_gc::BodyTracer<'_>| {};
        let a = from_values_with_roots(
            &mut heap,
            &mut [
                Value::number_i32(0),
                Value::number_i32(1),
                Value::number_i32(2),
                Value::number_i32(3),
                Value::number_i32(4),
                Value::number_i32(5),
            ],
            otter_gc::SitePlacement::Young(0),
            &mut external_visit,
        )
        .unwrap();

        assert_eq!(len(a, &heap), 6);
        assert_eq!(dense_element_kind(a, &heap), DenseElementKind::PackedInt32);
        assert_eq!(get(a, &heap, 0).as_f64(), Some(0.0));
        assert_eq!(get(a, &heap, 5).as_f64(), Some(5.0));

        // A slice copies the range's words into its own slab of the same
        // representation; a hole inside the range refuses it.
        let mut source = a;
        let sliced = slice_plain_dense(&mut heap, &mut source, |_| 2..5, &mut external_visit)
            .expect("plain dense range")
            .unwrap();
        assert_eq!(len(sliced, &heap), 3);
        assert_eq!(
            dense_element_kind(sliced, &heap),
            DenseElementKind::PackedInt32
        );
        assert_eq!(get(sliced, &heap, 0).as_f64(), Some(2.0));
        assert_eq!(get(sliced, &heap, 2).as_f64(), Some(4.0));
        set(sliced, &mut heap, 0, Value::boolean(true)).unwrap();
        assert_eq!(
            get(source, &heap, 2).as_f64(),
            Some(2.0),
            "the source keeps its words"
        );
        set_length(source, &mut heap, 9).unwrap();
        assert!(slice_plain_dense(&mut heap, &mut source, |_| 4..8, &mut external_visit).is_none());
        let tail = slice_plain_dense(&mut heap, &mut source, |_| 1..3, &mut external_visit)
            .expect("hole-free prefix range")
            .unwrap();
        assert_eq!(get(tail, &heap, 1).as_f64(), Some(2.0));
    }

    #[test]
    fn numeric_holes_fill_to_packed_and_tagged_is_terminal() {
        let mut heap = fresh_heap();
        let a = alloc_array_old_for_fixture(&mut heap).unwrap();
        set_length(a, &mut heap, 70).unwrap();
        assert_eq!(dense_element_kind(a, &heap), DenseElementKind::Empty);

        set(a, &mut heap, 0, Value::number_i32(0)).unwrap();
        assert_eq!(dense_element_kind(a, &heap), DenseElementKind::PackedDouble);
        for index in 1..70 {
            set(a, &mut heap, index, Value::number_f64(index as f64 + 0.25)).unwrap();
        }
        assert_eq!(dense_element_kind(a, &heap), DenseElementKind::PackedDouble);
        assert_eq!(get(a, &heap, 69).as_f64(), Some(69.25));

        set(a, &mut heap, 7, Value::boolean(true)).unwrap();
        assert_eq!(dense_element_kind(a, &heap), DenseElementKind::Tagged);
        set(a, &mut heap, 7, Value::number_i32(7)).unwrap();
        assert_eq!(dense_element_kind(a, &heap), DenseElementKind::Tagged);
        assert_eq!(get(a, &heap, 7), Value::number_i32(7));
    }

    #[test]
    fn descending_integer_writes_repack_after_the_last_hole() {
        let mut heap = fresh_heap();
        let a = alloc_array_old_for_fixture(&mut heap).unwrap();
        set(a, &mut heap, 73, Value::number_i32(i32::MIN)).unwrap();
        assert_eq!(dense_element_kind(a, &heap), DenseElementKind::HoleyInt32);
        assert_eq!(get(a, &heap, 73), Value::number_i32(i32::MIN));
        assert!(!has_own_element(a, &heap, 72));
        assert_eq!(plain_dense_has(a, &heap, 72, false), None);
        assert_eq!(plain_dense_has(a, &heap, 72, true), Some(false));
        assert_eq!(plain_dense_has(a, &heap, 73, false), Some(true));

        for index in (0..73).rev() {
            set(a, &mut heap, index, Value::number_i32(index as i32)).unwrap();
        }
        assert_eq!(dense_element_kind(a, &heap), DenseElementKind::PackedInt32);
        set_length(a, &mut heap, 400).unwrap();
        assert_eq!(dense_element_kind(a, &heap), DenseElementKind::PackedInt32);
        assert_eq!(get(a, &heap, 73), Value::number_i32(i32::MIN));
        assert!(!has_own_element(a, &heap, 399));
        set_length(a, &mut heap, 74).unwrap();
        assert_eq!(dense_element_kind(a, &heap), DenseElementKind::PackedInt32);
        assert!(delete_index_property(a, &mut heap, 64));
        assert_eq!(dense_element_kind(a, &heap), DenseElementKind::HoleyInt32);
        set(a, &mut heap, 5, Value::number_f64(-0.0)).unwrap();
        assert_eq!(dense_element_kind(a, &heap), DenseElementKind::HoleyDouble);
        assert_eq!(
            get(a, &heap, 5).as_f64().unwrap().to_bits(),
            (-0.0f64).to_bits()
        );
        assert!(!has_own_element(a, &heap, 64));
        assert_eq!(get(a, &heap, 73), Value::number_i32(i32::MIN));
        assert_eq!(plain_dense_has(a, &heap, 64, true), Some(false));
        set(a, &mut heap, 65, Value::undefined()).unwrap();
        assert_eq!(plain_dense_has(a, &heap, 64, true), Some(false));
        assert_eq!(plain_dense_has(a, &heap, 65, false), Some(true));
    }

    #[test]
    fn numeric_growth_preserves_values_and_bitmap_transitions() {
        let mut heap = fresh_heap();
        let a = from_elements_old_for_fixture(
            &mut heap,
            [Value::number_f64(-0.0), Value::number_f64(f64::NAN)],
        )
        .unwrap();
        assert_eq!(dense_element_kind(a, &heap), DenseElementKind::PackedDouble);

        set(a, &mut heap, 5, Value::number_f64(5.5)).unwrap();
        assert_eq!(dense_element_kind(a, &heap), DenseElementKind::HoleyDouble);
        assert!(get(a, &heap, 0).as_f64().unwrap().is_sign_negative());
        assert!(get(a, &heap, 1).as_f64().unwrap().is_nan());
        for index in 2..5 {
            set(a, &mut heap, index, Value::number_f64(index as f64)).unwrap();
        }
        assert_eq!(dense_element_kind(a, &heap), DenseElementKind::PackedDouble);
        assert_eq!(get(a, &heap, 5).as_f64(), Some(5.5));

        assert!(delete_index_property(a, &mut heap, 3));
        assert_eq!(dense_element_kind(a, &heap), DenseElementKind::HoleyDouble);
        assert!(!has_own_element(a, &heap, 3));
        set(a, &mut heap, 3, Value::number_i32(3)).unwrap();
        assert_eq!(dense_element_kind(a, &heap), DenseElementKind::PackedDouble);
    }

    #[test]
    fn numeric_truncate_republishes_dense_cache() {
        let mut heap = fresh_heap();
        let a = from_elements_old_for_fixture(
            &mut heap,
            [Value::number_f64(1.25), Value::number_f64(2.5)],
        )
        .unwrap();

        set(a, &mut heap, 4, Value::hole()).unwrap();
        assert_eq!(dense_element_kind(a, &heap), DenseElementKind::HoleyDouble);
        set_length(a, &mut heap, 2).unwrap();
        assert_eq!(dense_element_kind(a, &heap), DenseElementKind::PackedDouble);
        heap.read_payload(a, |body| {
            assert_eq!(body.dense_len(), 2);
            assert!(body.element_cache_is_current(&heap));
        });

        assert_eq!(push(a, &mut heap, Value::number_f64(3.75)).unwrap(), 3);
        assert_eq!(get(a, &heap, 2).as_f64(), Some(3.75));
    }

    #[test]
    fn out_of_range_read_is_undefined() {
        let mut heap = fresh_heap();
        let a = alloc_array_old_for_fixture(&mut heap).unwrap();
        assert_eq!(get(a, &heap, 0), Value::undefined());
    }

    #[test]
    fn out_of_range_write_extends_with_holes() {
        let mut heap = fresh_heap();
        let a = alloc_array_old_for_fixture(&mut heap).unwrap();
        set(a, &mut heap, 2, Value::boolean(true)).unwrap();
        assert_eq!(len(a, &heap), 3);
        // Public reads observe `Value::undefined()` for absent slots,
        // even though the body stores `hole` internally.
        assert_eq!(get(a, &heap, 0), Value::undefined());
        assert_eq!(get(a, &heap, 1), Value::undefined());
        assert_eq!(get(a, &heap, 2), Value::boolean(true));
        // `has_own_element` distinguishes the two: holes report `false`,
        // explicit values report `true`.
        assert!(!has_own_element(a, &heap, 0));
        assert!(!has_own_element(a, &heap, 1));
        assert!(has_own_element(a, &heap, 2));
        // Out-of-range index is also absent.
        assert!(!has_own_element(a, &heap, 99));
    }

    #[test]
    fn length_assignment_preserves_non_configurable_index() {
        let mut heap = fresh_heap();
        let a = from_elements_old_for_fixture(
            &mut heap,
            [
                Value::number_i32(0),
                Value::number_i32(1),
                Value::number_i32(2),
                Value::number_i32(3),
            ],
        )
        .unwrap();
        set_index_accessor(a, &mut heap, 2, Some(Value::undefined()), None).unwrap();
        set_index_flags(a, &mut heap, 2, PropertyFlags::new(false, false, false)).unwrap();

        assert!(!set_length_checked(a, &mut heap, 2).unwrap());

        assert_eq!(len(a, &heap), 3);
        assert!(get_index_accessor(a, &heap, 2).is_some());
        assert_eq!(
            get_index_flags(a, &heap, 2),
            Some(PropertyFlags::new(false, false, false))
        );
        assert!(!has_own_element(a, &heap, 3));
    }

    #[test]
    fn length_assignment_stops_at_highest_present_blocker() {
        let mut heap = fresh_heap();
        let scope = otter_gc::HandleScope::new(heap.handle_stack());
        let a = alloc_array_old_for_fixture(&mut heap).unwrap();
        let _root = scope.local(a, &heap);
        let fixed = PropertyFlags::new(false, false, false);
        set(a, &mut heap, 0, Value::boolean(true)).unwrap();
        set_index_flags(a, &mut heap, 0, fixed).unwrap();
        set(a, &mut heap, 1_000_000, Value::boolean(true)).unwrap();
        set_index_flags(a, &mut heap, 1_000_000, fixed).unwrap();
        set(a, &mut heap, 2_000_000, Value::boolean(true)).unwrap();
        // Descriptor metadata without a corresponding property cannot block deletion.
        set_index_flags(a, &mut heap, 1_500_000, fixed).unwrap();
        assert!(!set_length_checked(a, &mut heap, 0).unwrap());
        assert_eq!(len(a, &heap), 1_000_001);
        assert!(has_own_element(a, &heap, 1_000_000));
        assert!(!has_own_element(a, &heap, 2_000_000));
        assert!(get_index_flags(a, &heap, 1_500_000).is_none());
        assert_eq!(get_index_flags(a, &heap, 0), Some(fixed));
    }

    #[test]
    fn indexed_integrity_preserves_holes_and_existing_attributes() {
        let mut heap = fresh_heap();
        let scope = otter_gc::HandleScope::new(heap.handle_stack());
        let array = alloc_array_old_for_fixture(&mut heap).unwrap();
        let _root = scope.local(array, &heap);
        set(array, &mut heap, 2, Value::number_i32(1)).unwrap();
        set(array, &mut heap, 65, Value::number_i32(2)).unwrap();
        set(array, &mut heap, 1_000_000, Value::undefined()).unwrap();
        set_index_accessor(array, &mut heap, 5, None, None).unwrap();
        set_index_flags(array, &mut heap, 2, PropertyFlags::new(false, false, true)).unwrap();

        set_indexed_integrity_level(array, &mut heap, false).unwrap();
        assert!(test_indexed_integrity_level(array, &heap, false));
        assert!(!test_indexed_integrity_level(array, &heap, true));
        assert!(get_index_flags(array, &heap, 65).unwrap().writable());
        assert_eq!(
            get_index_flags(array, &heap, 5),
            Some(PropertyFlags::new(false, true, false))
        );
        assert!(!delete_index_property(array, &mut heap, 5));
        assert!(!delete_index_property(array, &mut heap, 1_000_000));
        assert!(delete_index_property(array, &mut heap, 64));
        set(array, &mut heap, 64, Value::number_i32(4)).unwrap();
        assert!(!has_own_element(array, &heap, 64));
        set(array, &mut heap, 65, Value::number_i32(8)).unwrap();
        set(array, &mut heap, 1_000_000, Value::number_i32(9)).unwrap();
        set_length_checked(array, &mut heap, 2_000_000).unwrap();
        assert!(!set_length_checked(array, &mut heap, 0).unwrap());
        assert_eq!(len(array, &heap), 1_000_001);
        set_indexed_integrity_level(array, &mut heap, true).unwrap();
        prevent_extensions(array, &mut heap).unwrap();
        set_indexed_integrity_level(array, &mut heap, false).unwrap();
        assert!(test_indexed_integrity_level(array, &heap, true));
        set(array, &mut heap, 65, Value::undefined()).unwrap();
        set(array, &mut heap, 1_000_000, Value::undefined()).unwrap();
        assert_eq!(get(array, &heap, 65), Value::number_i32(8));
        assert_eq!(get(array, &heap, 1_000_000), Value::number_i32(9));
        assert_eq!(own_indices(array, &heap), [2, 5, 65, 1_000_000]);
        assert_eq!(
            get_index_flags(array, &heap, 2),
            Some(PropertyFlags::new(false, false, false))
        );
        assert!(get_index_flags(array, &heap, 64).is_none());
        assert!(get_index_accessor(array, &heap, 5).is_some());
        assert!(!get_index_flags(array, &heap, 1_000_000).unwrap().writable());
    }

    #[test]
    fn sealed_holes_and_individually_fixed_slots_obey_length_rules() {
        let mut heap = fresh_heap();
        let scope = otter_gc::HandleScope::new(heap.handle_stack());
        let array = alloc_array_old_for_fixture(&mut heap).unwrap();
        let _root = scope.local(array, &heap);
        set(array, &mut heap, 3, Value::number_i32(1)).unwrap();
        set(array, &mut heap, 99, Value::number_i32(2)).unwrap();
        assert!(delete_index_property(array, &mut heap, 99));
        set_index_accessor(array, &mut heap, 65, None, None).unwrap();
        prevent_extensions(array, &mut heap).unwrap();
        assert!(!test_indexed_integrity_level(array, &heap, false));
        let fixed = PropertyFlags::new(false, true, false);
        for key in [3, 65] {
            set_index_flags(array, &mut heap, key, fixed).unwrap();
        }
        assert!(test_indexed_integrity_level(array, &heap, false));
        set_indexed_integrity_level(array, &mut heap, false).unwrap();
        assert!(!set_length_checked(array, &mut heap, 0).unwrap());
        assert_eq!(len(array, &heap), 66);
        set_length_writable(array, &mut heap, false).unwrap();
        assert!(test_indexed_integrity_level(array, &heap, true));
    }

    #[test]
    fn dense_integrity_needs_only_descriptor_exceptions() {
        let mut heap = fresh_heap();
        let scope = otter_gc::HandleScope::new(heap.handle_stack());
        let array =
            from_elements_old_for_fixture(&mut heap, (0..4096).map(Value::number_i32)).unwrap();
        let _root = scope.local(array, &heap);
        let exceptions = |heap: &GcHeap| {
            heap.read_payload(array, |body| {
                body.with_exotic(heap, |slots| {
                    slots.unwrap().property_flags.as_ref().map(HashMap::len)
                })
            })
        };
        set_indexed_integrity_level(array, &mut heap, false).unwrap();
        assert_eq!(exceptions(&heap), None);
        assert!(!can_fast_fill_dense_range(array, &heap, 0, 1));
        assert_eq!(
            set_plain_dense_slot(array, &mut heap, 0, Value::null(), false, None),
            Err(crate::element_feedback::StoreMiss::Other)
        );
        assert!(!delete_index_property(array, &mut heap, 3));
        assert!(!set_length_checked(array, &mut heap, 1).unwrap());
        assert_eq!(len(array, &heap), 4096);
        let sealed = PropertyFlags::new(true, true, false);
        let fixed = PropertyFlags::new(false, true, false);
        set_index_flags(array, &mut heap, 11, sealed).unwrap();
        assert_eq!(exceptions(&heap), None);
        set_index_flags(array, &mut heap, 11, fixed).unwrap();
        assert_eq!(exceptions(&heap), Some(1));
        set(array, &mut heap, 11, Value::null()).unwrap();
        assert_eq!(get(array, &heap, 11), Value::number_i32(11));
        set_indexed_integrity_level(array, &mut heap, true).unwrap();
        assert_eq!(exceptions(&heap), None);
        assert_eq!(get_index_flags(array, &heap, 11), Some(fixed));
        assert_eq!(get_index_flags(array, &heap, 4095), Some(fixed));
        assert_eq!(get_index_flags(array, &heap, 4096), None);
    }

    #[test]
    fn dense_views_distinguish_holes_from_matches_across_representations() {
        for target in [
            Value::number_i32(7),
            Value::number(NumberValue::Double(1.5)),
            Value::boolean(true),
        ] {
            let mut heap = fresh_heap();
            let array =
                from_elements_old_for_fixture(&mut heap, [target, Value::hole(), target]).unwrap();
            let matcher = crate::abstract_ops::StrictMatcher::new(target, &heap);
            assert_eq!(
                plain_dense_index_of(array, &heap, &matcher, 0),
                Some(Some(0))
            );
            assert_eq!(plain_dense_index_of(array, &heap, &matcher, 1), None);
            assert_eq!(
                plain_dense_index_of(array, &heap, &matcher, 2),
                Some(Some(2))
            );
            assert_eq!(plain_dense_index_of(array, &heap, &matcher, 3), Some(None));
            let mut output = smallvec::smallvec![Value::undefined()];
            assert!(!copy_plain_dense(array, &heap, &mut output));
            assert_eq!(output.as_slice(), &[Value::undefined()]);
            with_elements(array, &heap, |view| {
                assert!(view.iter().eq([target, Value::hole(), target]));
                assert_eq!(view.get(3), None);
            });
        }
    }

    #[test]
    fn explicit_undefined_distinguished_from_hole() {
        let mut heap = fresh_heap();
        let a = from_elements_old_for_fixture(&mut heap, [Value::undefined()]).unwrap();
        // Explicit undefined is a real own element.
        assert!(has_own_element(a, &heap, 0));
        assert_eq!(get(a, &heap, 0), Value::undefined());
    }

    #[test]
    fn hole_does_not_escape_via_pop() {
        let mut heap = fresh_heap();
        let a = alloc_array_old_for_fixture(&mut heap).unwrap();
        set(a, &mut heap, 1, Value::boolean(true)).unwrap();
        // Tail is the explicit value.
        assert_eq!(pop(a, &mut heap), Value::boolean(true));
        // Next pop pulls the leading hole — must surface as
        // `undefined`, never as the internal sentinel.
        assert_eq!(pop(a, &mut heap), Value::undefined());
        assert!(is_empty(a, &heap));
    }

    #[test]
    fn indexed_presence_skips_holes() {
        let mut heap = fresh_heap();
        let a = alloc_array_old_for_fixture(&mut heap).unwrap();
        set(a, &mut heap, 2, Value::boolean(true)).unwrap();
        // Hole index — own-property lookup returns `None` so
        // callers can fall back to the prototype chain.
        assert!(!has_own_element(a, &heap, 0));
        // Filled index — own-property lookup returns the value.
        assert!(has_own_element(a, &heap, 2));
        assert_eq!(get(a, &heap, 2), Value::boolean(true));
    }

    #[test]
    fn push_and_pop() {
        let mut heap = fresh_heap();
        let a = alloc_array_old_for_fixture(&mut heap).unwrap();
        assert_eq!(push(a, &mut heap, Value::boolean(true)).unwrap(), 1);
        assert_eq!(push(a, &mut heap, Value::null()).unwrap(), 2);
        assert_eq!(pop(a, &mut heap), Value::null());
        assert_eq!(pop(a, &mut heap), Value::boolean(true));
        assert_eq!(pop(a, &mut heap), Value::undefined());
        assert!(is_empty(a, &heap));
    }

    #[test]
    fn copying_handle_shares_storage() {
        let mut heap = fresh_heap();
        let a = alloc_array_old_for_fixture(&mut heap).unwrap();
        let b = a;
        push(a, &mut heap, Value::boolean(true)).unwrap();
        assert!(ptr_eq(a, b));
        assert_eq!(get(b, &heap, 0), Value::boolean(true));
    }
}
