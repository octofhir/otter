//! JavaScript object value with hidden-class shape storage and
//! ECMA-262 §6.1.7.1 property descriptors.
//!
//! Each property carries the canonical attribute triple
//! `(writable, enumerable, configurable)` plus a body that is either
//! a `[[Value]]` (data property) or a `([[Get]], [[Set]])` accessor
//! pair. Ordinary fast objects use collector-owned [`shape_body::ShapeBody`]
//! hidden classes; raw heap fixtures and delete-shaped objects fall back to a
//! per-object dictionary key list.
//!
//! Shaped allocation fills omitted fields directly in their destination.
//! Only caller-supplied values require pending roots.
//! Cached reads retain one resident borrow through the shape check and
//! the inline word load, including its physical bounds check.
//! Shape-guarded stores reuse the field bank and defining shape, resolving
//! the current storage under the collector's write pin.
//!
//! # Storage
//!
//! Every read / write / write-barrier path takes an explicit
//! `&otter_gc::GcHeap` (or `&mut`) so the single-mutator invariant is visible in
//! the type system. Assignment takes the actual mutable receiver slot and
//! returns `Result<bool, OutOfMemory>`: rejection and allocator refusal remain
//! distinct. Construction enters descriptor installation with explicit flags.
//! No thread-local heap lookup is permitted in this module.
//!
//! `JsObject` is therefore a 4-byte compressed offset
//! ([`otter_gc::Gc<ObjectBody>`]); cloning a handle is `Copy`.
//!
//! # Contents
//! - Deferred namespace state and the URL of a pending evaluation.
//! - [`PropertyFlags`] — packed `(writable, enumerable, configurable)`
//!   bitfield.
//! - [`PropertyDescriptor`] / [`DescriptorKind`] — public descriptor
//!   surface used by `Object.defineProperty` and friends.
//! - [`PropertyLookup`] — the result of an own-property probe (data
//!   value, accessor descriptor, or absent).
//! - [`SetOutcome`] — what the runtime should do after a property
//!   write resolved through the prototype chain (write data, invoke
//!   setter, or reject).
//! - [`StorePropertyTransition`] / [`StorePropertyTransitionKind`] and
//!   guarded StoreProperty replay records and
//!   their allocation-free native subset. [append_cached_field] commits a
//!   resident addition using the matched layout and its live bank capacity.
//! - [`ShapeState`] / [`LookupFact`] — immutable hidden-class semantics.
//! - `ordinary_set` and `descriptor_install` — assignment gates and the sole
//!   rooted descriptor publication owner.
//! - [`host_data`] stores opaque values in typed pages and traces JS-bearing records in place.
//! - `materialize` prepares dictionary keys, attributes and relocation in one shape walk.
//! - Field reads consume the offset and attributes from one slot resolution.
//! - Mapped arguments read their traced parameter cell in place of the stored word.
//! - [receiver] allocates a constructor receiver with its complete storage.
//! - [ExoticSlots] keeps one pointer to lazy prototype-chain and dictionary-layout watchpoints.
//! - Native constructors trace one target shared by calls and construction.
//! - Primitive brands initialize the exotic sidecar before its first publication.
//! - `symbol_table` — one managed ordered descriptor table for objects/arrays.
//! - [`field_type`] — shape-owned nullish and exact-shape field summaries.
//! - [`JsObject`] / [`ObjectBody`] / [`Properties`] — the public object handle,
//!   the GC-allocated storage, and the read-only view used by JSON
//!   serialisation and `Object.keys` enumeration.
//! - [`HostDataTracer`] / [`HostCodeLivenessTracer`] — safe paired visitors for
//!   host payloads that retain JavaScript values.
//! - [error_stack::ErrorStackBody] holds immutable captured records borrowed through the heap.
//! - `intrinsic_brand` — enduring canonical Array prototype classification.
//!
//! # Invariants
//! - Field reads, writes and tracing select checked slices of the inline or
//!   suffix bank. Only initialization touches uninitialized prefix storage.
//! - Dictionary descriptors own the live bank length. Finish compaction
//!   against the old shape before publishing the new descriptor extent.
//! - Insertion order is encoded by the GC shape chain, or by
//!   `dictionary_keys` when an object has left fast-shape mode.
//! - A frozen object's slots all carry `writable = false` (data) and
//!   `configurable = false`; in addition the object is non-extensible.
//! - A sealed object's slots all carry `configurable = false` and the
//!   object is non-extensible (writable may still be true).
//! - Accessor descriptors never carry a `writable` bit — its slot is
//!   reused as a discriminator (always `false`).
//! - Runtime ICs and native guards treat provisional lineages as ordinary
//!   shaped layouts; only allocation plans reject a provisional root. Delete
//!   changes the actual shape or dictionary identity without a separate latch.
//! - Generated shape proofs reject opaque chain links: non-ordinary
//!   prototypes, String-wrapper virtual keys, and host payloads whose property
//!   semantics can substitute values outside the ordinary slot table.
//! - Runtime transaction rollback may force-remove only the own data slot that
//!   still holds its expected published value; it never invokes an accessor or
//!   removes a replacement installed by re-entrant code.
//! - Every object has a shape, and the shape fixes its `[[Prototype]]`: a
//!   keyed shape of its prototype's lineage, or that lineage's dictionary
//!   shape in dictionary mode. A prototype change is a shape change; nothing
//!   else stores the prototype.
//! - Every physical inline word is initialized before publication. A stopped
//!   walk uses the cell extent, including unused constructor slack.
//! - A shape fixes inline capacity as well as prototype. Overflow slabs hold
//!   only the suffix; inline prefix words never migrate. Capacity roots are
//!   cached per prototype, capacity and complete immutable state.
//! - GC shape layouts are immutable except for constructor slack completion;
//!   scalar stability and field summaries widen monotonically. One heap-owned
//!   interner owns canonical shape transitions.
//! - Every data field accepts any valid Value word, including offset doubles.
//!   Reads, copies and tracing preserve the stored word without changing its
//!   numeric representation or the object's geometry.
//! - Every live shaped data field contributes to its defining shape's summary
//!   at birth, store and adoption into an independent lineage. Collector
//!   handle rewrites do not change these scalar summaries.
//! - Dictionary string-slot redefinitions and bulk integrity changes retire
//!   the structural identity and any changed watched-slot layout proof before
//!   publishing descriptors. A bulk change retires each proof domain once.
//! - Every store of a `Gc<…>`-bearing `Value` into a slot, every
//!   prototype-changing shape install, and every symbol-property write records
//!   the store through [`otter_gc::GcHeap::record_write`] so the
//!   generational and incremental marker observe the new pointer.
//! - Traced host payloads enumerate the same strong slots for moving-GC
//!   tracing and the allocation-free dynamic-code liveness census.
//! - Exotic sidecars keep direct nullable edges for native callbacks, primitive
//!   wrappers and the rendered stack. A snapshot emits only scalar state and these traced edges.
//!   The restore hook constructs fresh host and watchpoint storage.
//! - A canonical Array prototype carries its intrinsic brand in its existing
//!   exotic metadata; that identity outlives the realm which created it.
//!
//! # See also
//! - <https://tc39.es/ecma262/#sec-property-attributes>
//! - <https://tc39.es/ecma262/#sec-ordinary-object-internal-methods-and-internal-slots>
//! - <https://tc39.es/ecma262/#sec-ordinarydefineownproperty>
//! - <https://tc39.es/ecma262/#sec-ordinaryset>
//! - [GC API](../../../docs/book/src/engine/gc-api.md)
//! - [Event loop](../../../docs/book/src/engine/event-loop.md)

use crate::heap_read::CurrentEdit as _;
use crate::heap_read::CurrentMutation as _;
use crate::heap_read::CurrentPayload as _;
use crate::heap_read::RootCurrent as _;
use otter_gc::raw::LocalTransfer as _;
use std::any::Any;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::Value;
use crate::bigint::BigIntValue;
use crate::native_function::{NativeFunction, NativeFunctionBody};
use crate::number::NumberValue;
use crate::property_atom::{AtomId, AtomizedPropertyKey};
use crate::proxy::JsProxy;
use crate::string::JsString;
use crate::symbol::JsSymbol;
use otter_gc::BodyTracer;
use otter_gc::GcHeap;
use otter_gc::heap::{PendingRoots, SlabPayload, SlabWriter, WordPayload};
use otter_gc::trace::WordTrace;
use smallvec::SmallVec;

mod host_data;
use host_data::{HostData, Traced};
use otter_gc::host_refs::ErasedPageKey;

mod descriptor;
mod descriptor_core;
pub(crate) use descriptor_core::validate_descriptor_partial;
mod descriptor_install;
pub(crate) use descriptor_install::{
    append_string, append_symbol, assign_field, define_at, define_symbol, prepare_string,
    publish_shaped, write_resolved_data,
};
mod descriptor_mutation;
mod dictionary;
pub use dictionary::{DICT_KEYS_BODY_TYPE_TAG, DictionaryLayout};
use dictionary::{DictKeysBody, DictKeysHandle, table_for_install as dict_keys_table_for_install};
pub(crate) use dictionary::{alloc_data_dictionary, dictionary_has_enumerable_string_keys};
mod field_location;
pub mod field_type;
pub(crate) mod membership;
mod ordinary_set;
pub(crate) mod plain_record;
pub(crate) use ordinary_set::{
    SlotLocation, own_assignment, resolve_assignment, store_dictionary_string,
};
mod own_slot_cache;
pub(crate) use own_slot_cache::OwnSlotCache;
mod symbol_slots;
pub(crate) mod symbol_table;
pub use field_location::{FieldLayout, FieldLocation};
use symbol_table::{SymbolPropsBody, SymbolPropsHandle};
mod integrity_transition;
mod intrinsic_brand;
pub(crate) use intrinsic_brand::{is_array_prototype, mark_array_prototype};
mod key_order;
mod lookup;
mod materialize;
#[cfg(test)]
mod persistent_fields_tests;
pub(crate) mod prototype_validity;
mod receiver;
pub(crate) use receiver::{
    alloc_constructor_receiver, try_alloc_initialized_receiver, try_alloc_register_object,
};
pub(crate) mod shape_body;
mod shape_cache;
pub(crate) mod shape_interner;
mod shape_key_storage;
pub(crate) mod shape_keys;
#[cfg(test)]
mod shape_lookup_tests;
mod shape_runtime;
mod shape_state;
mod state_transition;
pub use shape_state::{LookupFact, ShapeState};
mod shape_transition;
#[cfg(test)]
mod shaped_fixtures;
#[cfg(test)]
pub(crate) use shaped_fixtures::append_shaped_data_for_fixture;
pub mod slot_slab;

pub use descriptor::{
    DescriptorKind, PartialPropertyDescriptor, PropertyDescriptor, PropertyFlags,
};
pub(crate) use key_order::array_index_property_name;
pub use lookup::{PropertyLookup, SetOutcome, SetRejectReason};
pub(crate) use shape_body::ShapeBody;
pub(crate) use shape_body::ShapeHandle;
pub(crate) use shape_body::{
    SHAPE_BODY_ID_OFFSET, SHAPE_BODY_INLINE_CAPACITY_OFFSET, SHAPE_BODY_PROPERTY_COUNT_OFFSET,
    SHAPE_BODY_PROTOTYPE_OFFSET, SHAPE_BODY_STATE_OFFSET,
};
pub use shape_keys::ShapeLookupLayout;
pub(crate) use shape_runtime::ShapeRuntime;
#[cfg(test)]
pub(crate) use shape_transition::capture_store_property_transition;
#[cfg(test)]
pub(crate) use shape_transition::capture_store_property_transition_with_shape;
pub(crate) use shape_transition::{
    ShapeStore, StorePropertyAppend, StorePropertyTransition, StorePropertyTransitionKind,
    TransitionTarget, shape_store,
};

/// Id 0 is reserved: [`ShapeId::UNASSIGNED`].
static NEXT_SHAPE_ID: AtomicU64 = AtomicU64::new(1);

fn next_shape_id() -> ShapeId {
    ShapeId(NEXT_SHAPE_ID.fetch_add(1, Ordering::Relaxed))
}

/// The next shape id this process would mint — captured into a
/// snapshot so a restoring process never re-issues an id the image's
/// shapes (or dictionary objects) already carry. Shape ids key the
/// property caches; a collision hands one object another's slots.
pub(crate) fn snapshot_next_shape_id() -> u64 {
    NEXT_SHAPE_ID.load(Ordering::Relaxed)
}

/// Advance the shape-id counter past every id a restored image
/// carries. `fetch_max` keeps it monotonic when several isolates
/// restore into one process.
pub(crate) fn bump_next_shape_id_to(minimum: u64) {
    NEXT_SHAPE_ID.fetch_max(minimum, Ordering::Relaxed);
}

/// Rust-owned, non-traced data attached to a JavaScript object.
///
/// This convenience marker is for payloads that contain no JavaScript values.
/// Payloads which retain JavaScript references use
/// [`TracedHostObjectData`] and [`HostValueSlot`] instead. The explicit empty
/// implementation is intentional: choosing the untraced path must be visible
/// at the payload type, rather than silently applying to every Rust type.
pub trait HostObjectData: Any {}

/// One collector-rewritten JavaScript reference inside traced host data.
///
/// The representation is deliberately private. A slot can only be populated
/// from, or materialized into, a rooted [`crate::Local`] through
/// [`crate::NativeScope`]. This prevents an extension from retaining a raw VM
/// value across an allocating safepoint.
pub struct HostValueSlot {
    value: Value,
}

impl HostValueSlot {
    /// Create an empty (`undefined`) host slot.
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            value: Value::undefined(),
        }
    }

    /// Remove the strong JavaScript reference from this slot.
    pub fn clear(&mut self) {
        self.value = Value::undefined();
    }

    /// Whether the slot currently contains no JavaScript reference.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.value.is_undefined()
    }

    pub(crate) fn value(&self) -> Value {
        self.value
    }

    pub(crate) fn replace(&mut self, value: Value) {
        self.value = value;
    }

    pub(crate) fn from_value(value: Value) -> Self {
        Self { value }
    }
}

impl Default for HostValueSlot {
    fn default() -> Self {
        Self::empty()
    }
}

impl std::fmt::Debug for HostValueSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostValueSlot")
            .field("empty", &self.is_empty())
            .finish_non_exhaustive()
    }
}

/// Safe visitor exposed to [`TracedHostObjectData`] implementations.
///
/// It only accepts [`HostValueSlot`] fields and never exposes the collector's
/// raw slot visitor or heap. Implementations must enumerate each strong slot
/// exactly once and must not allocate or re-enter JavaScript while tracing.
pub struct HostDataTracer<'a> {
    visitor: &'a mut dyn FnMut(&mut Value),
}

/// Allocation-free function-id visitor paired with [`HostDataTracer`].
pub struct HostCodeLivenessTracer<'a> {
    visitor: &'a mut dyn FnMut(u32),
}

impl HostCodeLivenessTracer<'_> {
    /// Visit one strong host slot for dynamic-code reachability.
    pub fn trace(&mut self, slot: &HostValueSlot) {
        crate::code_liveness::visit_value(&slot.value, self.visitor);
    }
}

impl HostDataTracer<'_> {
    /// Trace one strong host slot.
    pub fn trace(&mut self, slot: &mut HostValueSlot) {
        (self.visitor)(&mut slot.value);
    }
}

/// Explicit tracing contract for Rust host-object payloads that retain
/// JavaScript values.
///
/// Extensions store references only in [`HostValueSlot`] fields and enumerate
/// those fields from [`Self::trace_gc_slots`]. The collector invokes the method
/// while the mutator is stopped, allowing moving collections to rewrite the
/// opaque slots in place without exposing any raw GC API to the extension.
pub trait TracedHostObjectData: Any {
    /// Enumerate every strong JavaScript slot owned by this payload.
    fn trace_gc_slots(&mut self, tracer: &mut HostDataTracer<'_>);

    /// Enumerate the same strong slots without allocating during a code census.
    fn visit_function_ids(&self, tracer: &mut HostCodeLivenessTracer<'_>);
}

/// One mapped arguments index aliased to a slot of the parameter-scope
/// context (§10.4.4.7 CreateMappedArgumentsObject ParameterMap).
#[derive(Debug, Clone, Copy)]
pub(crate) struct MappedArgumentEntry {
    /// The aliased argument index; its key is the index's canonical string.
    pub(crate) index: u32,
    pub(crate) slot: u16,
}

/// The ParameterMap of a mapped arguments object: every entry aliases a slot
/// of the one parameter-scope context.
#[derive(Debug)]
pub(crate) struct MappedArguments<'scope> {
    pub(crate) context: otter_gc::Local<'scope, crate::context::ContextBody>,
    pub(crate) entries: SmallVec<[MappedArgumentEntry; 4]>,
}

#[derive(Debug)]
struct MappedArgumentsData {
    context: crate::context::ContextHandle,
    entries: SmallVec<[MappedArgumentEntry; 4]>,
}

/// A mapped argument's aliased binding: the parameter-scope context and slot.
type MappedCell = (crate::context::ContextHandle, u16);

fn mapped_read(heap: &impl crate::heap_read::HeapRead, (context, slot): MappedCell) -> Value {
    crate::context::read_slot(heap, context, slot).unwrap_or_else(Value::undefined)
}

fn mapped_write(heap: &mut otter_gc::GcHeap, (context, slot): MappedCell, value: Value) {
    crate::context::write_slot(heap, context, slot, value);
}

/// Host object access failure.
#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum HostObjectError {
    /// Object has no host-owned payload.
    #[error("object has no host data")]
    Missing,
    /// Object has host data, but not the requested Rust type.
    #[error("host data type mismatch: expected {expected}, found {found}")]
    TypeMismatch {
        /// Requested Rust type.
        expected: &'static str,
        /// Stored Rust type.
        found: &'static str,
    },
}

/// Legal `[[Prototype]]` slot values.
#[derive(Debug, Clone)]
pub enum ObjectPrototype {
    /// `null` prototype.
    Null,
    /// Ordinary object prototype.
    Object(JsObject),
    /// Non-ordinary object-like prototype represented outside
    /// [`JsObject`], such as a function value.
    Value(Value),
    /// Proxy object prototype.
    Proxy(JsProxy),
}

impl ObjectPrototype {
    fn as_value(&self) -> Option<Value> {
        match self {
            Self::Null => None,
            Self::Object(obj) => Some(Value::object(*obj)),
            Self::Value(value) => Some(*value),
            Self::Proxy(proxy) => Some(Value::proxy(*proxy)),
        }
    }
}

// ---------- internal slot storage -----------------------------------------

/// Owned accessor pair for descriptor interchange. Symbol tables encode
/// presence bits alongside two tagged words. String-keyed slots refer to
/// an [`AccessorCellBody`] in the flat value array.
#[derive(Debug, Clone)]
struct AccessorPair {
    getter: Option<Value>,
    setter: Option<Value>,
}

/// Reserved [`otter_gc::SafeTraceable::TYPE_TAG`] for [`AccessorCellBody`].
///
/// Next free tag after `EVAL_EXTENSION_BODY_TYPE_TAG = 0x2E`; distinct from every
/// other GC body so the `type_tag → trace` table dispatch stays unambiguous.
pub const ACCESSOR_CELL_TYPE_TAG: u8 = 0x2F;

/// GC-allocated `([[Get]], [[Set]])` pair for a string-keyed accessor slot.
///
/// A string-keyed accessor slot stores a handle to this cell in the object's
/// flat value array (the same place a data slot stores its value), so
/// per-object slot metadata ([`SlotMeta`]) carries only a `is_accessor`
/// discriminator and never the getter/setter payload. `undefined` encodes an
/// absent getter/setter — an accessor descriptor cannot carry an `undefined`
/// function, so the sentinel is unambiguous.
#[derive(otter_macros::Pelt)]
#[pelt(tag = ACCESSOR_CELL_TYPE_TAG, image_trace_once, image_scalars)]
pub struct AccessorCellBody {
    /// `[[Get]]` — a callable, or `undefined` when absent.
    pub getter: Value,
    /// `[[Set]]` — a callable, or `undefined` when absent.
    pub setter: Value,
}

/// Byte offset of [`AccessorCellBody::getter`] from an accessor cell value,
/// which is its header's address.
pub const ACCESSOR_CELL_GETTER_BYTE: u32 =
    (otter_gc::header::HEADER_SIZE + std::mem::offset_of!(AccessorCellBody, getter)) as u32;
/// Byte offset of [`AccessorCellBody::setter`] from an accessor cell value.
pub const ACCESSOR_CELL_SETTER_BYTE: u32 =
    (otter_gc::header::HEADER_SIZE + std::mem::offset_of!(AccessorCellBody, setter)) as u32;

impl AccessorCellBody {
    pub(crate) fn visit_function_ids(&self, visitor: &mut dyn FnMut(u32)) {
        crate::code_liveness::visit_value(&self.getter, visitor);
        crate::code_liveness::visit_value(&self.setter, visitor);
    }
}

/// Allocate an [`AccessorCellBody`] for an accessor pair and return a
/// pointer-tagged [`Value`] referencing it, suitable for the flat value
/// array. `obj` is rooted across the allocation: the cell alloc is a GC
/// safepoint that can relocate young objects, so the receiver handle is
/// yielded as a rewriteable root and read back relocated.
pub(crate) fn alloc_accessor_cell(
    heap: &mut GcHeap,
    obj: &mut JsObject,
    getter: Option<Value>,
    setter: Option<Value>,
) -> Result<Value, otter_gc::OutOfMemory> {
    let body = AccessorCellBody {
        getter: getter.unwrap_or(Value::undefined()),
        setter: setter.unwrap_or(Value::undefined()),
    };
    let cell = with_rooted_receiver(obj, heap, |heap, _| heap.alloc(body))?;
    Ok(Value::from_cell(cell.raw()))
}

/// Read the `(getter, setter)` pair from an accessor slot's flat value,
/// mapping the `undefined` sentinel back to `None`.
fn read_accessor_cell(
    heap: &impl crate::heap_read::HeapRead,
    cell_value: Value,
) -> (Option<Value>, Option<Value>) {
    let Some(cell) = cell_value.as_cell::<AccessorCellBody>() else {
        return (None, None);
    };
    heap.read_payload(cell, |body| {
        let getter = (!body.getter.is_undefined()).then_some(body.getter);
        let setter = (!body.setter.is_undefined()).then_some(body.setter);
        (getter, setter)
    })
}

/// Property kind discriminant. The data **value** is stored out-of-line —
/// in the object's flat value array for string-keyed slots, or in
/// [`SlotData::value`] for symbol slots and descriptor interchange — so the
/// JIT can read a monomorphic data property by fixed byte offset.
#[derive(Debug, Clone)]
enum SlotKind {
    /// Data property; the value lives in the flat value array.
    Data,
    /// Accessor property; getter/setter boxed (cold path).
    Accessor(AccessorPair),
}

impl SlotKind {
    fn accessor(getter: Option<Value>, setter: Option<Value>) -> Self {
        SlotKind::Accessor(AccessorPair { getter, setter })
    }

    fn is_data(&self) -> bool {
        matches!(self, SlotKind::Data)
    }
}

/// Per-slot metadata for a string-keyed own property. The matching value
/// lives at the same index in the object's flat value array
/// ([`ObjectBody::data_value`]): a data property's `[[Value]]`, or a handle
/// to the slot's [`AccessorCellBody`] when `is_accessor` is set.
#[derive(Debug, Clone, Copy)]
#[repr(C)]
pub(crate) struct SlotMeta {
    pub(crate) flags: PropertyFlags,
    /// `true` when the flat value at this index is an [`AccessorCellBody`]
    /// handle rather than a data value. The hidden class records the same
    /// discriminator (`own_is_accessor`); this per-slot copy is the
    /// authoritative source for dictionary-mode
    /// objects whose slots have diverged from the shape.
    pub(crate) is_accessor: bool,
    /// `true` once a compiled proof reads this dictionary slot's value
    /// directly (see [`watch_dictionary_slot`]). Redefining a watched slot's
    /// kind or attributes advances the object's slot-layout epoch; an
    /// unwatched slot's redefinition leaves every other key's proof intact.
    watched: bool,
}

impl SlotMeta {
    /// Metadata for a default-attributes data slot
    /// (`writable / enumerable / configurable` all `true`).
    fn data_default() -> Self {
        Self {
            flags: PropertyFlags::data_default(),
            is_accessor: false,
            watched: false,
        }
    }
}

/// Descriptor interchange for validation, merging and symbol record
/// encoding. Only [`SlotKind::Data`] uses the separate value field.
#[derive(Debug, Clone)]
pub(crate) struct SlotData {
    flags: PropertyFlags,
    kind: SlotKind,
    value: Value,
}

impl SlotData {
    fn from_descriptor(desc: PropertyDescriptor) -> Self {
        match desc.kind {
            DescriptorKind::Data { value } => Self {
                flags: desc.flags,
                kind: SlotKind::Data,
                value,
            },
            DescriptorKind::Accessor { getter, setter } => Self {
                flags: desc.flags,
                kind: SlotKind::accessor(getter, setter),
                value: Value::undefined(),
            },
        }
    }

    /// Lower into index-aligned `(metadata, flat value)` for storage in the
    /// object's `slots` + value array. A data slot stores its `[[Value]]`
    /// directly; an accessor slot allocates an [`AccessorCellBody`] and
    /// stores the cell handle, rooting `obj` across the allocation.
    pub(crate) fn into_flat(
        self,
        heap: &mut GcHeap,
        obj: &mut JsObject,
    ) -> Result<(SlotMeta, Value), otter_gc::OutOfMemory> {
        match self.kind {
            SlotKind::Data => Ok((
                SlotMeta {
                    flags: self.flags,
                    is_accessor: false,
                    watched: false,
                },
                self.value,
            )),
            SlotKind::Accessor(pair) => {
                let cell = alloc_accessor_cell(heap, obj, pair.getter, pair.setter)?;
                Ok((
                    SlotMeta {
                        flags: self.flags,
                        is_accessor: true,
                        watched: false,
                    },
                    cell,
                ))
            }
        }
    }

    fn to_descriptor(&self) -> PropertyDescriptor {
        slot_descriptor(self.flags, &self.kind, self.value)
    }

    fn to_lookup(&self) -> PropertyLookup {
        slot_lookup(self.flags, &self.kind, self.value)
    }
}

/// Build a [`PropertyDescriptor`] from split slot parts (`value` ignored
/// for accessors).
fn slot_descriptor(flags: PropertyFlags, kind: &SlotKind, value: Value) -> PropertyDescriptor {
    PropertyDescriptor {
        flags,
        kind: match kind {
            SlotKind::Data => DescriptorKind::Data { value },
            SlotKind::Accessor(pair) => DescriptorKind::Accessor {
                getter: pair.getter,
                setter: pair.setter,
            },
        },
    }
}

/// Build a [`PropertyLookup`] from split slot parts (`value` ignored for
/// accessors).
fn slot_lookup(flags: PropertyFlags, kind: &SlotKind, value: Value) -> PropertyLookup {
    match kind {
        SlotKind::Data => PropertyLookup::Data { value, flags },
        SlotKind::Accessor(pair) => PropertyLookup::Accessor {
            getter: pair.getter,
            setter: pair.setter,
            flags,
        },
    }
}

// ---------- shape (hidden class) ------------------------------------------

/// VM-local hidden-class identity for interpreter inline-cache guards.
///
/// Snapshot child indexes preserve these internal ids. They have no
/// JavaScript-observable meaning.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(transparent)]
pub(crate) struct ShapeId(u64);

impl ShapeId {
    /// No identity: an empty cache way, or a sidecar that never held a
    /// dictionary object's identity.
    pub(crate) const UNASSIGNED: Self = Self(0);

    /// Raw VM-local id. Exposed to the [`crate::inspect`] snapshot
    /// surface so embedder DTOs can carry a stable identity without
    /// publishing the wrapper type itself.
    #[must_use]
    pub(crate) const fn raw(self) -> u64 {
        self.0
    }

    /// Rebuild an identity captured in scalar metadata.
    #[must_use]
    pub(crate) const fn from_raw(raw: u64) -> Self {
        Self(raw)
    }

    #[cfg(test)]
    pub(crate) const fn for_test(raw: u64) -> Self {
        Self::from_raw(raw)
    }
}

/// Atom-aware own-property hit metadata.
///
/// This keeps the first inline-cache slice small: named property opcodes can
/// learn the receiver shape, property atom, and slot offset without changing
/// object storage or descriptor semantics yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub(crate) struct AtomOwnPropertyHit {
    /// Shape observed on the receiver object.
    pub(crate) shape_id: ShapeId,
    /// GC handle of the observed shape, the fast reject of a cached hit.
    /// Not traced: hidden classes are collectable and a later shape may take
    /// a collected one's cell, so every consumer also compares
    /// [`Self::shape_id`], which is never reused (the shared lookup cache is
    /// pruned instead, because generated probes compare only the handle).
    /// `Gc::null()` in dictionary mode.
    pub(crate) shape: ShapeHandle,
    /// Atomized named-property key from the executable context.
    pub(crate) atom_id: AtomId,
    /// String-keyed own-property slot offset.
    pub(crate) slot: u16,
    /// `true` when the slot held a plain data property at install. Under a
    /// matching shape with attributes not overridden in place, the slot kind
    /// is fixed, so a data hit reads the value without consulting the shape's
    /// per-slot attributes.
    pub(crate) is_data: bool,
}

/// Atom-aware property lookup result.
#[derive(Debug, Clone)]
pub(crate) struct AtomPropertyLookup {
    /// Metadata for the slot that produced [`Self::lookup`], if the hit was a
    /// string-keyed ordinary object property.
    pub(crate) hit: Option<AtomOwnPropertyHit>,
    /// Descriptor-shaped lookup result used by today's interpreter semantics.
    pub(crate) lookup: PropertyLookup,
}

// ---------- JsObject ------------------------------------------------------

/// Reserved [`otter_gc::SafeTraceable::TYPE_TAG`] for [`ObjectBody`].
///
/// Distinct from `UPVALUE_CELL_TYPE_TAG = 0x10` (task 76).
pub const OBJECT_BODY_TYPE_TAG: u8 = 0x11;

/// GC-allocated storage backing every [`JsObject`] handle.
///
/// Per ECMA-262 §10.1, ordinary objects carry a hidden-class
/// [`Shape`], an aligned slot table, an optional `[[Prototype]]`,
/// a list of symbol-keyed own properties. Its hidden class owns immutable
/// extensibility and lookup facts. Mutation flows through [`crate::heap_read::CurrentMutation::edit_current`]
/// (writers) and reads through [`otter_gc::GcHeap::read_payload`]
/// (readers). Every store of a `Gc<…>`-bearing field is recorded through
/// [`otter_gc::GcHeap::record_write`].
///
/// The fixed body is 16 bytes — shape, slab and sidecar handles plus padding —
/// and is followed in the same cell by [`Self::inline_capacity`] in-object
/// value slots, sized per allocation site (object literals by their property
/// count, constructor receivers by the learned field count). The shape owns
/// immutable capacity; immutable semantic state lives in its hidden class; the
/// header bytes at [`otter_gc::header::HEADER_BODY_BYTES_OFFSET`] belong to
/// the collector's allocation-site tag.
/// The live slot count is the shape's property count, or the sidecar's
/// dictionary slot count for a dictionary-mode object, so appending to a
/// shaped object stores a slot and a shape and nothing else.
/// String-keyed slot `i` stays inline when `i < shape.inline_capacity`.
/// Otherwise it occupies suffix word `i - shape.inline_capacity`. Slab growth
/// never moves or copies the inline prefix.
///
/// # Spec
///
/// - <https://tc39.es/ecma262/#sec-ordinary-object-internal-methods-and-internal-slots>
/// - <https://tc39.es/ecma262/#sec-ordinarypreventextensions>
#[repr(C, align(8))]
pub struct ObjectBody {
    /// GC-managed hidden class for fast ordinary objects. First field so
    /// the JIT can read the shape token at a fixed byte offset
    /// ([`OBJECT_BODY_SHAPE_OFFSET`]) for monomorphic guard checks.
    shape: ShapeHandle,
    /// Out-of-line string-keyed own-property values once the object grows
    /// past its in-object capacity, indexed relative to the overflow suffix. A data slot
    /// stores its `[[Value]]` directly; an accessor slot stores a handle to
    /// its [`AccessorCellBody`]. Slot flags and data/accessor kind live in
    /// the shape for ordinary shaped objects, or in materialized metadata
    /// for dictionary objects.
    ///
    /// Null until an overflow suffix is needed. The slab is a GC body carrying its
    /// words in the same cell ([`slot_slab`]), not a `Vec`: an object that
    /// owned malloc storage could not be captured into a page image, and a
    /// restored copy would alias the original buffer.
    slab: slot_slab::SlotSlabHandle,
    /// Lazily-allocated rare/exotic slots — symbol-keyed properties, host
    /// data, native `[[Call]]`/`[[Construct]]`, primitive-wrapper internal
    /// slots, the Date/Error/raw-JSON/arguments markers, and a dictionary-mode
    /// object's keys, descriptors and structural identity. Null for plain
    /// objects and class instances (the overwhelming common case), so an
    /// ordinary object pays only for the compressed sidecar handle.
    exotic: ExoticSlot,
}

impl ObjectBody {
    /// A dictionary has no shape-owned summaries. Dropping the final
    /// field retains the same owners for the entire surviving prefix.
    #[inline]
    fn adopt_shared_shape(&mut self, shape: ShapeHandle) {
        debug_assert!(
            shape_body::is_dictionary_of(shape) || shape_body::parent_of(self.shape) == shape
        );
        let previous = std::mem::replace(&mut self.shape, shape);
        self.retire_shape(previous);
    }

    /// Replayed layouts can have independent defining shapes. Return only
    /// the number of retained slots. Their values are read after this edit.
    fn adopt_lineage(&mut self, shape: ShapeHandle) -> field_type::RetainedFields {
        let live = self.slot_count();
        let previous = std::mem::replace(&mut self.shape, shape);
        self.retire_shape(previous);
        field_type::RetainedFields::for_change(self, previous, live)
    }

    /// The former shape remains live through this noncollecting change.
    #[inline]
    fn retire_shape(&self, previous: ShapeHandle) {
        if previous == self.shape {
            return;
        }
        if shape_body::state_of(previous).is_dictionary() {
            self.with_exotic(|exotic| exotic.watchpoints.invalidate_layout());
        }
        shape_body::note_left(previous);
    }

    /// Retire dependent proofs before changing a watched prototype.
    #[inline]
    fn invalidate_prototype_proofs(&self) {
        if self.state().is_prototype() {
            self.with_exotic(|e| e.watchpoints.invalidate_chain())
                .expect("prototype sidecar");
        }
    }

    /// Immutable semantic facts of this exact hidden class.
    #[inline]
    pub fn state(&self) -> ShapeState {
        shape_body::state_of(self.shape)
    }

    /// `[[Extensible]]`, owned by the hidden class.
    #[inline]
    pub(crate) fn extensible(&self) -> bool {
        self.state().is_extensible()
    }

    /// Whether ordinary named-slot lookup is insufficient for this object.
    #[inline]
    pub(crate) fn chain_link_opaque(&self) -> bool {
        self.state().is_opaque()
    }

    /// Number of in-object value slots in this cell.
    #[inline]
    pub(crate) fn inline_capacity(&self) -> usize {
        shape_body::inline_capacity_of(self.shape)
    }
}

impl WordPayload for ObjectBody {
    type Word = u64;
}

/// Largest shape-owned persistent inline prefix. Larger objects retain this
/// prefix and keep only the remaining fields in an overflow slab.
pub(crate) const MAX_INLINE_CAPACITY: usize = 64;

/// Persistent prefix capacity for empty objects without a size hint:
/// `{}`, `Object.create`, and incrementally built runtime records.
pub(crate) const DEFAULT_INLINE_CAPACITY: usize = 4;

/// In-object capacity for an allocation site that knows its property count.
#[inline]
pub(crate) fn inline_capacity_for(count: usize) -> usize {
    count.min(MAX_INLINE_CAPACITY)
}

/// In-object capacity for a constructor receiver expected to hold `fields`
/// own properties: exactly that many, or the empty-object default while the
/// constructor's instance size is still unknown.
#[inline]
pub(crate) fn receiver_inline_capacity(fields: usize) -> usize {
    if fields == 0 {
        DEFAULT_INLINE_CAPACITY
    } else {
        inline_capacity_for(fields)
    }
}

/// Cell bytes of an ordinary object with `capacity` in-object slots,
/// header included.
#[inline]
pub(crate) const fn object_cell_bytes(capacity: usize) -> usize {
    FieldLayout::current().cell_bytes(capacity)
}

/// Rarely-used `ObjectBody` slots, boxed out of the hot object so plain
/// objects stay small. Every field here is absent on a plain `{}` / class
/// instance; presence implies a wrapper object, host object, callable/
/// constructor builtin, Date, Error, raw-JSON, or arguments exotic.
/// Reserved [`otter_gc::SafeTraceable::TYPE_TAG`] for [`ExoticSlots`].
pub const EXOTIC_SLOTS_TYPE_TAG: u8 = 0x37;

/// Handle to an object's rare/exotic sidecar.
pub type ExoticHandle = otter_gc::Gc<ExoticSlots>;

/// The sidecar handle as [`ObjectBody`] stores it: one compressed handle,
/// zero when the object has no sidecar.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct ExoticSlot {
    handle: ExoticHandle,
}

pub(crate) const EXOTIC_CHILD: otter_gc::raw::OwnedChild<ObjectBody, ExoticSlots> =
    otter_gc::raw::OwnedChild::new(|body| &body.exotic.handle);

impl otter_gc::trace::ImageScalar for ExoticSlot {
    fn write_image_scalar(&self, dst: &mut [u8]) {
        self.handle.write_image_scalar(dst);
    }
}

impl ExoticSlot {
    /// An object with no sidecar.
    #[must_use]
    pub fn null() -> Self {
        Self::default()
    }

    /// The sidecar handle.
    #[must_use]
    pub fn get(self) -> ExoticHandle {
        self.handle
    }

    /// `true` when the object has no sidecar.
    #[must_use]
    pub fn is_null(self) -> bool {
        self.handle.is_null()
    }

    /// Install a sidecar.
    pub fn set(&mut self, handle: ExoticHandle) {
        self.handle = handle;
    }
}

/// Presence bits shared by the mutator and the heap image.
#[repr(u8)]
enum ExoticBrand {
    /// `[[IsRawJSON]]` (§25.5.3).
    RawJson = 1,
    /// Canonical `%Array.prototype%`, assigned only at bootstrap birth.
    ArrayPrototype = 2,
    /// `[[ErrorData]]` (§20.5).
    Error = 4,
    /// Arguments exotic (§10.4.4), independent of any parameter map.
    Arguments = 8,
    /// The native call target is also the constructor entry.
    NativeConstructor = 16,
}

/// Rare/exotic object state, kept out of [`ObjectBody`] so ordinary
/// objects stay small. GC handles live in this sidecar; host payloads and
/// prototype watchpoints own Rust storage and are severed on snapshot restore.
#[derive(Default)]
pub struct ExoticSlots {
    /// Allocate proof state only on first capture. Chain and dictionary
    /// layout proofs share storage but retire independently.
    watchpoints: prototype_validity::ObjectWatchpoints,
    /// Root shape of the objects whose `[[Prototype]]` is this object,
    /// created on first use. The root holds this object as its prototype, so
    /// the pair lives and dies together.
    instance_root: ShapeHandle,
    /// Insertion-ordered dictionary keys with their content-hash index,
    /// in a [`DictKeysBody`] of their own — null until the object leaves
    /// fast-shape mode.
    dictionary_keys: DictKeysHandle,
    /// Materialized per-slot metadata (flags + `is_accessor` discriminator),
    /// index-aligned with the flat value array. Present and authoritative only
    /// for dictionary-mode objects. Null for ordinary shape-owned attributes in the common
    /// shaped object, which derives per-slot attributes from the hidden
    /// class. Holds no GC handles; the handle is traced so the table
    /// relocates with the graph.
    slots: SlotMetaHandle,
    /// Symbol-keyed own properties, in a [`SymbolPropsBody`] of their
    /// own — null until the first symbol property is defined.
    symbol_props: SymbolPropsHandle,
    /// Rust-owned payload for host-backed objects and VM-internal side data.
    host_data: Option<HostData>,
    /// Native `[[Call]]` and, for constructor objects, `[[Construct]]`.
    call_native: otter_gc::Gc<NativeFunctionBody>,
    /// `[[BooleanData]]` for Boolean wrapper objects.
    boolean_data: bool,
    has_boolean_data: bool,
    /// `[[NumberData]]` for Number wrapper objects.
    /// Undefined when absent. Every number, including NaN and -0, is present.
    number_data: Value,
    /// `[[StringData]]` for String wrapper objects.
    string_data: crate::string::JsStringHandle,
    /// `[[SymbolData]]` for Symbol wrapper objects.
    symbol_data: crate::symbol::SymbolHandle,
    /// `[[BigIntData]]` for BigInt wrapper objects.
    bigint_data: crate::bigint::BigIntHandle,
    /// Independent [ExoticBrand] bits. Changing one preserves the others.
    brands: u8,
    /// `[[DateValue]]` for Date instances (UTC epoch ms, or NaN). §21.4.5.
    /// Undefined for non-dates. Invalid dates hold a numeric NaN.
    date_data: Value,
    /// Captured JS call-stack frames (top-of-stack first) recorded at
    /// the moment this error object was constructed, or installed by
    /// `Error.captureStackTrace`. Drives `Error.prototype.stack` and
    /// `util.getCallSites`. A generation-checked page key owns the frames.
    error_stack_frames: Option<ErrorStackHandle>,
    /// The `stack` string rendered at its first read; cleared when frames
    /// are captured again.
    error_stack_string: crate::string::JsStringHandle,
    /// Slot-layout epoch of a dictionary-mode object: which key occupies
    /// which slot with which kind and attributes. Unlike
    /// [`Self::dictionary_shape_id`] it survives appending a new key to an
    /// object already in dictionary mode — no existing key moves or changes
    /// kind — and advances on every other structural change: entering
    /// dictionary mode, deleting a key, or redefining a slot a compiled proof
    /// watches ([`watch_dictionary_slot`]). Generated proofs about one
    /// existing key (a global binding, a dictionary prototype's method) guard
    /// this word, so unrelated globals added after compilation do not retire
    /// them. `0` means "never in dictionary mode"; the counter saturates at
    /// `u32::MAX`, a value no proof may capture.
    dictionary_layout: u32,
    /// Structural identity of a dictionary-mode object, refreshed on every
    /// key-set change; [`ShapeId::UNASSIGNED`] once it adopts a shape.
    dictionary_shape_id: ShapeId,
}

impl ExoticSlots {
    #[inline]
    fn has_brand(&self, brand: ExoticBrand) -> bool {
        self.brands & brand as u8 != 0
    }

    #[inline]
    fn set_brand(&mut self, brand: ExoticBrand, present: bool) {
        if present {
            self.brands |= brand as u8;
        } else {
            self.brands &= !(brand as u8);
        }
    }

    /// The concrete type of the host payload, if the sidecar holds one; for
    /// a declared host class, the type of the data its instance cell holds.
    pub(crate) fn host_data_type(&self, heap: &GcHeap) -> Option<std::any::TypeId> {
        let data = self.host_data.as_ref()?.payload(heap.host_refs());
        Some(
            data.downcast_ref::<crate::marshal::HostInstance>()
                .map_or_else(|| data.type_id(), crate::marshal::HostInstance::data_type),
        )
    }

    /// The host payload's name, if the sidecar holds one: a declared host
    /// class's JavaScript name, any other payload's Rust type.
    pub(crate) fn host_data_name(&self, heap: &GcHeap) -> Option<&'static str> {
        let data = self.host_data.as_ref()?;
        Some(
            data.payload(heap.host_refs())
                .downcast_ref::<crate::marshal::HostInstance>()
                .map_or_else(
                    || data.payload_name(),
                    crate::marshal::HostInstance::class_name,
                ),
        )
    }
}

impl otter_gc::trace::SeverRestoredPayload for ExoticSlots {
    /// Initialize host data and watchpoints omitted by the image writer.
    /// The first lookup establishes fresh subscriptions for the restored
    /// chain. Scalar intrinsic brands survive restoration.
    fn sever_restored_payload(mut body: otter_gc::trace::Restoring<'_, Self>) {
        body.write(otter_gc::gc_field!(Self, host_data), None);
        body.write(otter_gc::gc_field!(Self, error_stack_frames), None);
        body.write(otter_gc::gc_field!(Self, watchpoints), Default::default());
    }
}

impl otter_gc::SafeTraceable for ExoticSlots {
    otter_gc::image_scalars!(
        instance_root,
        dictionary_keys,
        slots,
        symbol_props,
        call_native,
        boolean_data,
        has_boolean_data,
        number_data,
        string_data,
        symbol_data,
        bigint_data,
        brands,
        date_data,
        error_stack_string,
        dictionary_layout,
        dictionary_shape_id;
        skip host_data, watchpoints, error_stack_frames;
        |_body, tail| { assert!(tail.is_empty()); }
    );
    // Host payloads are severed before relocation. The remaining fields
    // contain only slots, with no addresses derived from another body.
    const IMAGE_TRACE_ONCE: bool = true;
    const TYPE_TAG: u8 = EXOTIC_SLOTS_TYPE_TAG;

    fn trace_slots_safe(&mut self, v: &mut BodyTracer<'_>) {
        if !self.instance_root.is_null() {
            v.handle(&mut self.instance_root);
        }
        if !self.symbol_props.is_null() {
            v.handle(&mut self.symbol_props);
        }
        // The metadata records hold no GC references, but the table CELL
        // is a heap object this sidecar keeps alive — an untraced handle
        // here is a table the next full collection frees out from under
        // the object.
        if !self.slots.is_null() {
            v.handle(&mut self.slots);
        }
        if !self.dictionary_keys.is_null() {
            v.handle(&mut self.dictionary_keys);
        }
        if !self.error_stack_string.is_null() {
            v.handle(&mut self.error_stack_string);
        }
        if !self.call_native.is_null() {
            v.handle(&mut self.call_native);
        }
        if let Some(HostData::Traced(data)) = self.host_data.as_mut() {
            data.trace_gc_slots(v);
        }
        // A symbol body owns its description. There is no duplicate
        // cached description to rebase on the wrapper sidecar.
        if !self.string_data.is_null() {
            v.handle(&mut self.string_data);
        }
        if !self.symbol_data.is_null() {
            v.handle(&mut self.symbol_data);
        }
        if !self.bigint_data.is_null() {
            v.handle(&mut self.bigint_data);
        }
    }
}

impl ExoticSlots {
    pub(crate) fn visit_function_ids(&self, visitor: &mut dyn FnMut(u32)) {
        if let Some(HostData::Traced(data)) = &self.host_data {
            data.visit_function_ids(visitor);
        }
    }
}

pub(crate) mod error_stack;
pub(crate) use error_stack::{
    ErrorStackDraft, ErrorStackHandle, error_stack_frame_drafts, error_stack_top_frame,
    set_error_stack, visit_error_stack_frames,
};
pub use error_stack::{error_stack_frames, set_error_stack_frames};

pub use shape_body::SHAPE_SYMBOL_KEYS_BYTE;

/// Byte offset, from the sidecar's cell header, of the symbol-keyed
/// property table handle in [`ExoticSlots`]. Generated proofs that no
/// symbol-keyed own property exists read it through the object's sidecar.
pub const EXOTIC_SLOTS_SYMBOL_PROPS_BYTE: u32 =
    (otter_gc::header::HEADER_SIZE + std::mem::offset_of!(ExoticSlots, symbol_props)) as u32;

/// Reserved [`otter_gc::SafeTraceable::TYPE_TAG`] for [`SlotMetaBody`].
pub const SLOT_META_BODY_TYPE_TAG: u8 = 0x3c;

mod slot_meta;
pub use slot_meta::SlotMetaBody;
pub(crate) use slot_meta::SlotMetaHandle;
use slot_meta::{Metas, slot_meta_table_from};

/// Only the owning module declares which sidecar fields own scalar tables.
pub(crate) struct TableLayout<T, W>(otter_gc::raw::TableUnits<ExoticSlots, T, W>);
impl<T, W> TableLayout<T, W> {
    pub(crate) fn into_spec(self) -> otter_gc::raw::TableUnits<ExoticSlots, T, W> {
        self.0
    }
}

const KEYS: TableLayout<DictKeysBody, u32> = TableLayout(otter_gc::raw::TableUnits::new(
    |sidecar| &sidecar.dictionary_keys,
    DictKeysBody::unit_count,
));
const METAS: TableLayout<SlotMetaBody, u8> = TableLayout(otter_gc::raw::TableUnits::new(
    |sidecar| &sidecar.slots,
    |table| SlotMetaBody::trailing_bytes(table.capacity()),
));

/// Make room for `additional` more symbol properties on `object`.
///
/// Ensures the sidecar and grows the symbol table when it is full, with
/// `object` and the caller's pending values rooted across both
/// allocations. Entries are copied behind the mutator's back, so the
/// edges the copy creates are remembered against the new table before
/// this returns.
///
/// # Errors
/// Propagates [`otter_gc::OutOfMemory`].
fn reserve_symbol_prop_capacity(
    object: &mut JsObject,
    heap: &mut otter_gc::GcHeap,
    additional: usize,
    external_visit: &mut PendingRoots<'_>,
) -> Result<(), otter_gc::OutOfMemory> {
    ensure_exotic_with_roots(object, heap, external_visit)?;
    let mut table = heap.read_payload(*object, |body| {
        body.with_exotic(|e| e.symbol_props)
            .expect("reserved sidecar")
    });
    let old = table;
    with_rooted_receiver(object, heap, |heap, _| {
        symbol_table::reserve_table(&mut table, heap, additional, external_visit)
    })?;
    if table != old {
        let sidecar = heap.read_payload(*object, |body| body.exotic.get());
        heap.store_field(sidecar, table, |exotic| &mut exotic.symbol_props);
    }
    Ok(())
}

/// Give `object` an exotic sidecar if it does not have one.
///
/// Creating the sidecar allocates, and an allocation can move the object,
/// so this runs outside the payload borrow with `object` rooted — the
/// same split property-slab growth uses. A no-op after the first call,
/// which is every write but one.
///
/// # Errors
/// Propagates [`otter_gc::OutOfMemory`].
pub fn ensure_exotic(
    object: &mut JsObject,
    heap: &mut otter_gc::GcHeap,
) -> Result<(), otter_gc::OutOfMemory> {
    ensure_exotic_with_roots(object, heap, &mut |_| {})
}

/// [`ensure_exotic`], with pending caller values rooted across the
/// sidecar allocation.
///
/// # Errors
/// Propagates [`otter_gc::OutOfMemory`].
pub(crate) fn ensure_exotic_with_roots(
    object: &mut JsObject,
    heap: &mut otter_gc::GcHeap,
    external_visit: &mut PendingRoots<'_>,
) -> Result<(), otter_gc::OutOfMemory> {
    if !heap.read_payload(*object, |body| body.exotic.is_null()) {
        return Ok(());
    }
    install_exotic(object, heap, ExoticSlots::default(), external_visit)
}

/// Existing sidecars are edited directly. On first use, apply the scalar
/// update to the pending payload before an allocation can move the owner.
fn with_exotic<A: crate::heap_read::RootData>(
    object: &mut JsObject,
    heap: &mut GcHeap,
    data: A,
    change: fn(&mut ExoticSlots, A),
) -> Result<(), otter_gc::OutOfMemory> {
    let current = heap.read_payload(*object, |body| body.exotic.get());
    if !current.is_null() {
        heap.edit_current(current, data, change);
        return Ok(());
    }
    let mut slots = ExoticSlots::default();
    change(&mut slots, data);
    install_exotic(object, heap, slots, &mut |_| {})
}

/// Publish the initialized sidecar to the rooted receiver only on success.
fn install_exotic(
    object: &mut JsObject,
    heap: &mut GcHeap,
    slots: ExoticSlots,
    external_visit: &mut PendingRoots<'_>,
) -> Result<(), otter_gc::OutOfMemory> {
    let sidecar: ExoticHandle = with_rooted_receiver(object, heap, |heap, _| {
        heap.alloc_variable_with_roots(slots, 0, external_visit)
    })?;
    let owner = *object;
    heap.store_with(owner, sidecar, (), |body, sidecar, ()| {
        body.exotic.set(sidecar);
        // A dictionary object leaves the shared empty identity the moment it
        // can hold keys: every sidecar-bearing dictionary object has an id
        // of its own, and its slot-layout epoch starts at the first provable
        // value (appends keep it; `0` would make it unprovable forever).
        if body.is_dictionary() {
            body.edit_exotic(|exotic| {
                exotic.dictionary_shape_id = next_shape_id();
                exotic.dictionary_layout = 1;
            });
        }
    });
    Ok(())
}

/// [`ensure_exotic`], with direct `Value` words kept live across the
/// sidecar allocation.
///
/// Property stores call this before the values have entered a traced object.
/// A young referent may therefore move while the sidecar is allocated; tracing
/// the caller-owned words here rewrites their embedded offsets in place.
///
/// # Errors
/// Propagates [`otter_gc::OutOfMemory`].
pub(crate) fn ensure_exotic_with_pending_values(
    object: &mut JsObject,
    heap: &mut otter_gc::GcHeap,
    pending: &mut [Value],
) -> Result<(), otter_gc::OutOfMemory> {
    ensure_exotic_with_roots(object, heap, &mut pending_roots(pending))
}

/// Byte offset of the shape token within an [`ObjectBody`] payload. The
/// JIT reads the shape handle here for the monomorphic IC guard.
pub(crate) const OBJECT_BODY_SHAPE_OFFSET: usize = std::mem::offset_of!(ObjectBody, shape);

/// Byte offset of a dictionary-mode object's slot-layout epoch inside its
/// [`ExoticSlots`] payload. Generated proofs about one existing key of a
/// dictionary-mode object compare this `u32` after proving the shape is a
/// dictionary shape and the sidecar present.
pub(crate) const EXOTIC_SLOTS_DICTIONARY_LAYOUT_OFFSET: usize =
    std::mem::offset_of!(ExoticSlots, dictionary_layout);

/// Offset of the instance root a prototype caches for its instances, which
/// generated receiver allocation installs as a fresh receiver's shape.
pub(crate) const EXOTIC_SLOTS_INSTANCE_ROOT_OFFSET: usize =
    std::mem::offset_of!(ExoticSlots, instance_root);
/// Byte offset of the 4-byte rare-state GC handle inside [`ExoticSlot`].
/// A zero word proves the complete sidecar is absent.
pub(crate) const OBJECT_BODY_EXOTIC_HANDLE_OFFSET: usize =
    std::mem::offset_of!(ObjectBody, exotic) + std::mem::offset_of!(ExoticSlot, handle);

// The JIT bakes these offsets into emitted property loads, receiver
// allocation and prototype-chain guards, so they are a frozen ABI: pin every
// one to its EXACT value (not `>=` / `%`) so an accidental field reorder is a
// compile error rather than a frozen JIT baking garbage. Update these literals
// deliberately, in lockstep with the JIT, when the body changes.
const _: () = assert!(OBJECT_BODY_SHAPE_OFFSET == 0);
const _: () = assert!(FieldLayout::current().slab_handle_byte == 12);
const _: () = assert!(OBJECT_BODY_EXOTIC_HANDLE_OFFSET == 8);
const _: () = assert!(FieldLayout::current().inline_values_byte == 24);
// The in-object slots must stay 8-aligned for the JIT's word loads.
const _: () = assert!(
    FieldLayout::current()
        .inline_values_byte
        .is_multiple_of(FieldLocation::WORD_BYTES)
);
const _: () = assert!(std::mem::align_of::<ObjectBody>() == 8);
const _: () = assert!(MAX_INLINE_CAPACITY <= u8::MAX as usize);

// Pin the fixed footprint: shape, slab and sidecar handles (the prototype is
// the shape's), padded to the slot alignment. Every in-object slot follows in
// the same cell.
const _: () = assert!(std::mem::size_of::<ObjectBody>() == 16);

impl ObjectBody {
    /// Enter (or stay in) dictionary mode for a key-set change: carry the
    /// live slot count into the sidecar, assign a fresh structural id, and
    /// publish the prepared dictionary shape with the same capacity and state.
    ///
    /// `append` marks a change that only appends a new key: when the object
    /// is already in dictionary mode every existing key keeps its slot, kind
    /// and attributes, so the slot-layout epoch
    /// ([`ExoticSlots::dictionary_layout`]) survives. Every other change —
    /// entering dictionary mode, deleting a key, clearing the key set — also
    /// advances the epoch. A dictionary object keeps its keys in the
    /// sidecar, so the sidecar exists whenever the object has a slot; an
    /// empty object without one carries its dictionary shape's own id.
    fn enter_dictionary_mode(&mut self, append: bool) {
        let advance_layout = !append || !self.is_dictionary();
        self.enter_dictionary_mode_as(next_shape_id(), advance_layout);
    }

    /// [`Self::enter_dictionary_mode`] under an assigned caller-provided
    /// structural id, or a fresh id when the caller passes `UNASSIGNED`.
    /// Captured transitions replay their assigned id; `advance_layout`
    /// advances the slot-layout epoch.
    pub(super) fn enter_dictionary_mode_as(&mut self, id: ShapeId, advance_layout: bool) {
        let id = if id == ShapeId::UNASSIGNED {
            next_shape_id()
        } else {
            id
        };
        self.invalidate_prototype_proofs();
        let dictionary = shape_body::dictionary_of(self.shape);
        if self.exotic.is_null() {
            debug_assert_eq!(
                self.slot_count(),
                0,
                "a dictionary object with slots owns a sidecar"
            );
            self.adopt_shared_shape(dictionary);
            return;
        }
        self.edit_exotic(|exotic| {
            exotic.dictionary_shape_id = id;
            if advance_layout {
                exotic.dictionary_layout = exotic.dictionary_layout.saturating_add(1);
                exotic.watchpoints.invalidate_layout();
            }
        });
        self.adopt_shared_shape(dictionary);
    }

    /// Advance a dictionary-mode object's slot-layout epoch, saturating at
    /// the unprovable `u32::MAX`.
    pub(super) fn advance_dictionary_layout(&mut self) {
        if !self.exotic.is_null() {
            self.edit_exotic(|exotic| {
                exotic.dictionary_layout = exotic.dictionary_layout.saturating_add(1);
                exotic.watchpoints.invalidate_layout();
            });
        }
    }

    /// Structural id of a dictionary-mode object: the sidecar's, or the
    /// dictionary shape's own id while the object has no key.
    fn dictionary_shape_id(&self) -> ShapeId {
        let empty = shape_body::id_of(self.shape);
        self.with_exotic(|exotic| {
            let id = exotic.dictionary_shape_id;
            if id == ShapeId::UNASSIGNED { empty } else { id }
        })
        .unwrap_or(empty)
    }

    /// A dictionary-mode object's slot-layout epoch; `0` when it has none.
    fn dictionary_layout(&self) -> u32 {
        self.with_exotic(|e| e.dictionary_layout).unwrap_or(0)
    }

    /// The shape owns the live count until the dictionary descriptors
    /// are published. Thereafter the descriptor table owns both the
    /// attributes and the extent of the value banks.
    #[inline]
    pub(crate) fn slot_count(&self) -> usize {
        if !self.is_dictionary() {
            return shape_body::property_count_of(self.shape) as usize;
        }
        self.meta_geometry().map_or(0, |(len, _)| len)
    }

    /// Total logical slots reserved by the persistent prefix and suffix slab.
    #[inline]
    fn slab_capacity(&self) -> usize {
        self.inline_capacity()
            + if self.slab.is_null() {
                0
            } else {
                crate::heap_read::property_suffix(self).read(slot_slab::SlotSlabBody::capacity)
            }
    }

    pub(crate) const SUFFIX: otter_gc::raw::ResidentSuffix<Self, slot_slab::SlotSlabBody> =
        otter_gc::raw::ResidentSuffix(|body| body.slab);

    #[inline]
    fn field_word(&self, field: FieldLocation) -> Value {
        let index = field.index() as usize;
        if field.is_inline() {
            debug_assert!(index < self.inline_capacity());
            crate::heap_read::load_inline(self, index)
        } else {
            crate::heap_read::load_property_suffix(self, index)
        }
    }

    #[inline]
    fn write_word(&mut self, index: usize, value: Value) {
        self.write_field(self.location_for_slot(index), value);
    }

    #[inline]
    fn write_field(&mut self, field: FieldLocation, value: Value) {
        let slot = field.index() as usize;
        if field.is_inline() {
            crate::heap_read::store_inline(self, slot, value);
        } else {
            crate::heap_read::store_property_suffix(self, slot, value);
        }
    }

    #[inline]
    fn location_for_slot(&self, index: usize) -> FieldLocation {
        FieldLocation::for_slot(
            u32::try_from(index).expect("slot exceeds u32"),
            self.inline_capacity(),
        )
    }

    /// Verification follows only this object's installed suffix.
    #[cfg(debug_assertions)]
    pub(crate) const RESIDENT_LAYOUT: otter_gc::raw::ResidentLayout<Self, slot_slab::SlotSlabBody> =
        otter_gc::raw::ResidentLayout(|body| body.slab, slot_slab::SlotSlabBody::capacity);

    /// Check storage bounds in a stable mutator view. Collector and image
    /// visitors must first finish rewriting fixed handles and do not call it.
    #[inline]
    pub(crate) fn debug_verify_field_layout(&self) {
        #[cfg(debug_assertions)]
        {
            debug_assert_object_shape_handle(self.shape, "field layout verification");
            shape_body::debug_verify_field_locations(self.shape);
            let (object_bytes, slab) = crate::heap_read::resident_layout(self);
            FieldLayout::current().debug_verify(
                self.inline_capacity(),
                object_bytes,
                self.slot_count(),
                slab,
            );
        }
    }

    /// Read the value word for string-keyed slot `i`.
    #[inline]
    fn slot_word(&self, i: usize) -> Value {
        self.debug_verify_field_layout();
        debug_assert!(i < self.slot_count(), "slab read out of range");
        self.field_word(self.location_for_slot(i))
    }

    /// Read the data value for string-keyed slot `i`.
    #[inline]
    fn data_value(&self, _heap: &impl crate::heap_read::HeapRead, i: usize) -> Value {
        self.slot_word(i)
    }

    /// Complete physical location, independent of the stored word's category.
    #[inline]
    fn data_location_for_slot(&self, index: usize) -> FieldLocation {
        self.location_for_slot(index)
    }

    /// Write a value into string-keyed slot `i`.
    #[inline]
    fn set_data_value(&mut self, i: usize, value: Value) {
        self.debug_verify_field_layout();
        self.invalidate_prototype_proofs();
        debug_assert!(i < self.slot_count(), "slab write out of range");
        self.write_word(i, value);
    }

    /// Write within reserved capacity. The new shape may still be rooted
    /// separately, so never use its future count as the physical bound.
    #[inline]
    fn write_reserved_word(&mut self, index: usize, value: Value) {
        self.debug_verify_field_layout();
        self.invalidate_prototype_proofs();
        assert!(
            index < self.slab_capacity(),
            "slab append past reserved capacity: index={index} capacity={}; \
             the caller must reserve through `reserve_slot_capacity` first",
            self.slab_capacity(),
        );
        self.write_word(index, value);
    }

    /// Slide the string-keyed words at `offsets` (ascending) down to
    /// `0..offsets.len()` and clear the rest: the dictionary layout of an
    /// object whose symbol-keyed slots just moved to its side table.
    fn compact_dictionary_slots(&mut self, offsets: &[usize]) {
        // The source shape still describes all words, including symbols.
        // Publish the shorter dictionary extent after the last source read.
        debug_assert!(!self.is_dictionary());
        let len = self.slot_count();
        for (index, &offset) in offsets.iter().enumerate() {
            debug_assert!(index <= offset, "compaction only slides words down");
            let value = self.slot_word(offset);
            self.write_word(index, value);
        }
        for index in offsets.len()..len {
            self.write_word(index, Value::undefined());
        }
    }

    /// Remove a dictionary slot and shift later words across the inline/suffix
    /// boundary without changing the shape-owned allocation geometry.
    #[inline]
    fn remove_slab_word(&mut self, i: usize) {
        self.invalidate_prototype_proofs();
        debug_assert!(self.is_dictionary(), "only dictionary objects remove slots");
        let len = self.slot_count();
        // A dictionary shift can cross the persistent-prefix boundary.
        for index in i..len - 1 {
            let value = self.slot_word(index + 1);
            self.write_word(index, value);
        }
        self.write_word(len - 1, Value::undefined());
    }

    /// Install a fully initialized larger out-of-line slab.
    ///
    /// The body never grows its own storage: growth is an allocation, and
    /// an allocation inside a property store is where an object gets moved
    /// out from under its own mutation. So the caller reserves first
    /// ([`reserve_slot_capacity`]) and the body only ever writes into
    /// capacity that already exists.
    fn adopt_slab(&mut self, slab: slot_slab::SlotSlabHandle) {
        debug_assert!(!slab.is_null(), "adopting a null slab");
        // A marked detached bank can outlive this owner. All fallible work
        // has finished and the new bank already holds the live edges.
        if !self.slab.is_null() {
            crate::heap_read::clear_property_suffix(self);
        }
        self.slab = slab;
        self.debug_verify_field_layout();
    }

    /// Dictionary keys, words and materialized attributes advance together.
    /// Shaped appends publish their defining shape in descriptor_install.
    fn push_dictionary_slot(&mut self, index: usize, meta: SlotMeta, value: Value) {
        debug_assert!(self.is_dictionary());
        debug_assert_eq!(self.slot_count(), index, "dictionary append desynced");
        self.write_reserved_word(index, value);
        self.edit_slots(|table, bytes| {
            debug_assert_eq!(table.len(), index, "materialized slots desynced");
            table.push(bytes, meta);
        });
    }

    /// Retire dictionary proofs before replacing a descriptor and its value.
    fn set_dictionary_slot(&mut self, i: usize, meta: SlotMeta, value: Value) {
        assert!(
            self.is_dictionary(),
            "in-place attributes require dictionary storage"
        );
        debug_assert!(
            self.slots_materialized(),
            "dictionary update needs materialized slots"
        );
        let previous = self.slot_meta(i);
        let changes = descriptor_mutation::DescriptorChanges::for_slot(previous, meta);
        changes.retire(self);
        self.set_data_value(i, value);
        self.edit_slots(|table, bytes| {
            table.set(
                bytes,
                i,
                SlotMeta {
                    watched: previous.watched && !changes.changed(),
                    ..meta
                },
            )
        });
    }

    /// Read descriptor facts from their sole shape or dictionary owner.
    #[inline]
    fn slot_attrs(
        &self,
        heap: &impl crate::heap_read::HeapRead,
        i: usize,
    ) -> (PropertyFlags, bool) {
        if !self.is_dictionary()
            && let Some(attrs) = shape_body::shape_slot_attrs(heap, self.shape, i as u32)
        {
            return attrs;
        }
        let meta = self.slot_meta(i);
        (meta.flags, meta.is_accessor)
    }

    /// Physical storage for validation, layout changes and unmapped reads.
    fn slot_data(
        &self,
        heap: &impl crate::heap_read::HeapRead,
        slot: shape_body::ShapeSlot,
    ) -> SlotData {
        let word = self.data_value(heap, slot.offset as usize);
        if slot.is_accessor {
            let (getter, setter) = read_accessor_cell(heap, word);
            SlotData {
                flags: slot.flags,
                kind: SlotKind::accessor(getter, setter),
                value: Value::undefined(),
            }
        } else {
            SlotData {
                flags: slot.flags,
                kind: SlotKind::Data,
                value: word,
            }
        }
    }

    /// Observable own reads use the ParameterMap when the slot is still
    /// aliased. Never fetch the stale physical value in that case.
    fn property_data(
        &self,
        heap: &impl crate::heap_read::HeapRead,
        key: &str,
        slot: shape_body::ShapeSlot,
    ) -> SlotData {
        if !slot.is_accessor
            && let Some(cell) = mapped_argument_cell(self, key)
        {
            return SlotData {
                flags: slot.flags,
                kind: SlotKind::Data,
                value: mapped_read(heap, cell),
            };
        }
        self.slot_data(heap, slot)
    }

    fn named_property(&self, heap: &GcHeap, key: &str, atom: AtomId) -> Option<SlotData> {
        let slot = own_atom_slot(heap, self, atom)?;
        Some(self.property_data(heap, key, slot))
    }

    /// Remove the string-keyed slot at `i`, shifting later values down so the
    /// materialized metadata and the flat value array stay index-aligned. Only
    /// reached on a materialized object (delete normalizes to dictionary mode,
    /// materializing per-slot metadata first), so `slots()` is authoritative.
    fn remove_slot(&mut self, i: usize) {
        // Shift using the old descriptor extent before retiring the slot.
        self.remove_slab_word(i);
        self.edit_slots(|table, bytes| table.remove(bytes, i));
    }

    // --- Lazily-boxed exotic slots -----------------------------------------
    // Reads return the field's default when no `ExoticSlots` is allocated;
    // mutators allocate the box on first write. Plain objects never touch it.

    /// The `[[Prototype]]`, which the shape fixes.
    #[inline]
    fn prototype(&self) -> ObjectPrototype {
        match shape_body::prototype_of(self.shape) {
            shape_body::ShapePrototype::Null => ObjectPrototype::Null,
            shape_body::ShapePrototype::Object(object) => ObjectPrototype::Object(object),
            shape_body::ShapePrototype::Value(value) => match value.as_proxy() {
                Some(proxy) => ObjectPrototype::Proxy(proxy),
                None => ObjectPrototype::Value(value),
            },
        }
    }

    /// `true` in dictionary mode: the object's keys live in its sidecar and
    /// its shape is its lineage's dictionary shape.
    #[inline]
    pub(crate) fn is_dictionary(&self) -> bool {
        shape_body::is_dictionary_of(self.shape)
    }

    /// The receiver key for a named cache. A dictionary shape authorizes
    /// only the dictionary handler, never a direct slot load.
    #[inline]
    pub(crate) fn receiver_shape(&self) -> ShapeHandle {
        self.shape
    }

    /// The hidden class that fixes this object's layout, or null in
    /// dictionary mode, where no shape does: every dictionary object of a
    /// lineage shares one dictionary shape whatever its keys.
    #[inline]
    pub(crate) fn keyed_shape(&self) -> ShapeHandle {
        if self.is_dictionary() {
            ShapeHandle::null()
        } else {
            self.shape
        }
    }

    /// Borrow the sidecar for one operation under the current object pin.
    #[inline]
    fn with_exotic<R>(&self, read: impl FnOnce(&ExoticSlots) -> R) -> Option<R> {
        crate::heap_read::read_exotic(self, read)
    }
    #[inline]
    fn try_edit_exotic<R>(&mut self, edit: impl FnOnce(&mut ExoticSlots) -> R) -> Option<R> {
        crate::heap_read::edit_exotic(self, edit)
    }
    /// The allocating phase must reserve the sidecar before publication.
    #[inline]
    fn edit_exotic<R>(&mut self, edit: impl FnOnce(&mut ExoticSlots) -> R) -> R {
        self.try_edit_exotic(edit).expect("reserved object sidecar")
    }

    fn has_host_data(&self) -> bool {
        self.with_exotic(|e| e.host_data.is_some()).unwrap_or(false)
    }

    /// Install `data` as the host payload when the sidecar holds none:
    /// `Some(true)` installed, `Some(false)` one was present, `None` the
    /// object has no sidecar to hold a payload.
    fn install_missing_host_data(&mut self, data: HostData) -> Option<bool> {
        self.try_edit_exotic(|e| {
            if e.host_data.is_some() {
                return false;
            }
            e.host_data = Some(data);
            true
        })
    }
    #[inline]
    fn boolean_data(&self) -> Option<bool> {
        self.with_exotic(|e| e.has_boolean_data.then_some(e.boolean_data))
            .flatten()
    }
    #[inline]
    fn number_data(&self) -> Option<NumberValue> {
        self.with_exotic(|e| e.number_data.as_number()).flatten()
    }
    #[inline]
    fn string_data(&self) -> Option<crate::string::JsStringHandle> {
        self.with_exotic(|e| e.string_data)
            .filter(|handle| !handle.is_null())
    }
    #[inline]
    fn symbol_data(&self) -> Option<crate::symbol::SymbolHandle> {
        self.with_exotic(|e| e.symbol_data)
            .filter(|handle| !handle.is_null())
    }
    #[inline]
    fn bigint_data(&self) -> Option<BigIntValue> {
        self.with_exotic(|e| e.bigint_data)
            .filter(|handle| !handle.is_null())
            .map(BigIntValue::from_handle)
    }
    #[inline]
    fn date_data(&self) -> Option<f64> {
        self.with_exotic(|e| e.date_data.as_f64()).flatten()
    }
    #[inline]
    fn is_raw_json(&self) -> bool {
        self.with_exotic(|e| e.has_brand(ExoticBrand::RawJson))
            .unwrap_or(false)
    }
    #[inline]
    fn error_data(&self) -> bool {
        self.with_exotic(|e| e.has_brand(ExoticBrand::Error))
            .unwrap_or(false)
    }
    #[inline]
    fn has_error_stack_frames(&self) -> bool {
        self.with_exotic(|e| e.error_stack_frames.is_some())
            .unwrap_or(false)
    }
    #[inline]
    fn is_arguments_object(&self) -> bool {
        self.with_exotic(|e| e.has_brand(ExoticBrand::Arguments))
            .unwrap_or(false)
    }
    #[inline]
    fn call_native(&self) -> Option<NativeFunction> {
        self.with_exotic(|e| e.call_native)
            .filter(|handle| !handle.is_null())
            .map(NativeFunction::from_gc)
    }
    #[inline]
    fn constructor_native(&self) -> Option<NativeFunction> {
        self.with_exotic(|e| {
            e.has_brand(ExoticBrand::NativeConstructor)
                .then(|| NativeFunction::from_gc(e.call_native))
        })
        .flatten()
    }
    #[inline]
    fn symbol_table(&self, heap: &GcHeap) -> Option<SymbolPropsHandle> {
        let sidecar = self.exotic.get();
        if sidecar.is_null() {
            return None;
        }
        let table = heap.read_payload(sidecar, |slots| slots.symbol_props);
        (!table.is_null()).then_some(table)
    }

    /// Each child is reloaded under the same read phase. No table reference
    /// can escape into a later edit or survive relocation.
    #[inline]
    fn with_symbol_props<R>(
        &self,
        heap: &GcHeap,
        visit: impl FnOnce(symbol_table::Entries<'_>) -> R,
    ) -> R {
        match self.symbol_table(heap) {
            Some(table) => symbol_table::read(heap, table, visit),
            None => visit(symbol_table::Entries::default()),
        }
    }

    #[inline]
    fn with_dict_keys<R>(&self, read: impl FnOnce(dictionary::Keys<'_>) -> R) -> Option<R> {
        self.with_exotic(|owner| {
            crate::heap_read::read_table(owner, KEYS, |body, words| {
                read(dictionary::Keys::new(body, words))
            })
        })?
    }

    fn dict_key_count(&self) -> usize {
        self.with_dict_keys(|keys| keys.len()).unwrap_or(0)
    }

    #[inline]
    fn dictionary_index_get(&self, atom: AtomId) -> Option<u32> {
        if atom == AtomId::NONE {
            return None;
        }
        self.with_dict_keys(|keys| keys.find(atom)).flatten()
    }

    /// `true` when per-slot metadata is materialized in [`ExoticSlots::slots`]
    /// and is the authoritative attribute source. Dictionary-mode objects
    /// materialize; the common shaped object
    /// derives attributes from the hidden class and carries none.
    #[inline]
    fn slots_materialized(&self) -> bool {
        self.is_dictionary()
    }

    #[inline]
    fn with_slots<R>(&self, read: impl FnOnce(Metas<'_>) -> R) -> Option<R> {
        self.with_exotic(|owner| {
            crate::heap_read::read_table(owner, METAS, |body, bytes| read(Metas::new(body, bytes)))
        })?
    }

    #[inline]
    fn slot_meta(&self, index: usize) -> SlotMeta {
        self.with_slots(|slots| slots.get(index))
            .flatten()
            .expect("materialized descriptor")
    }

    #[inline]
    fn meta_geometry(&self) -> Option<(usize, usize)> {
        self.with_exotic(|owner| {
            crate::heap_read::read_table(owner, METAS, |body, _| (body.len(), body.capacity()))
        })?
    }

    #[inline]
    fn edit_slots<R>(&mut self, edit: impl FnOnce(&mut SlotMetaBody, &mut [u8]) -> R) -> R {
        self.edit_exotic(|owner| crate::heap_read::edit_table(owner, METAS, edit))
            .expect("reserved metadata")
    }
}

impl std::fmt::Debug for ObjectBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ObjectBody")
            .field("has_shape", &!self.is_dictionary())
            .field("dictionary_len", &self.dict_key_count())
            .field("shape_state", &self.state())
            .field(
                "slot_count",
                &self.meta_geometry().map_or(0, |(len, _)| len),
            )
            .field(
                "has_prototype",
                &!matches!(self.prototype(), ObjectPrototype::Null),
            )
            .field("has_host_data", &self.has_host_data())
            .field(
                "mapped_arguments",
                &self
                    .with_exotic(|e| {
                        e.host_data
                            .as_ref()
                            .and_then(|d| match d {
                                HostData::Traced(v) => {
                                    v.payload().downcast_ref::<MappedArgumentsData>()
                                }
                                HostData::Paged(_) => None,
                            })
                            .map_or(0, |d| d.entries.len())
                    })
                    .unwrap_or(0),
            )
            .field("has_call_native", &self.call_native().is_some())
            .field(
                "has_constructor_native",
                &self.constructor_native().is_some(),
            )
            .field("has_boolean_data", &self.boolean_data().is_some())
            .field("has_number_data", &self.number_data().is_some())
            .field("has_string_data", &self.string_data().is_some())
            .field("has_symbol_data", &self.symbol_data().is_some())
            .field("has_date_data", &self.date_data().is_some())
            .field("extensible", &self.extensible())
            .finish()
    }
}

impl ObjectBody {
    /// Trace the fixed body's handles: shape, prototype, slab, sidecar.
    fn trace_fixed_slots(&mut self, v: &mut BodyTracer<'_>) {
        // No shape-validity assert here: an image restore traces bodies
        // while their handles still carry the capture isolate's offsets,
        // so a trace-entry read of the shape cell would dereference
        // pre-relocation state. The store paths keep the assert.
        // Every object names its shape, a dictionary object its lineage's
        // dictionary shape; the shape keeps the prototype alive.
        if !self.shape.is_null() {
            v.handle(&mut self.shape);
        }
        // The out-of-line slab is an ordinary GC body: trace the handle so a
        // moving collection rewrites it, and let the slab trace its own
        // words.
        if !self.slab.is_null() {
            debug_assert!(
                self.slab.offset() >= 0x1000 && self.slab.offset().is_multiple_of(8),
                "ObjectBody.slab holds a garbage handle {:#x}",
                self.slab.offset(),
            );
            v.handle(&mut self.slab);
        }
        // The exotic sidecar is its own GC body: trace the handle so a
        // moving collection rewrites it, and let the sidecar trace its own
        // slots through its `SafeTraceable` impl.
        if !self.exotic.is_null() {
            v.handle(&mut self.exotic.handle);
        }
    }
}

impl otter_gc::SafeTraceable for ObjectBody {
    const INLINE_RECORD: bool = true;
    otter_gc::image_scalars!(shape, slab, exotic; words);
    const IMAGE_TRACE_ONCE: bool = true;
    const TYPE_TAG: u8 = OBJECT_BODY_TYPE_TAG;
    const MAP: otter_gc::cell_map::MapLayout<Self> = otter_gc::cell_map::MapLayout::new(
        otter_gc::cell_map::MapWord::Shape,
        std::mem::offset_of!(Self, shape),
        |body: &Self| body.shape.offset(),
    );

    /// A remembered owner can be the only remembered parent of a young
    /// child stored in its old suffix. Follow that bank under its layout
    /// lock even when the slab has its own independent work item.
    fn trace_slots_safe(&mut self, v: &mut BodyTracer<'_>) {
        self.trace_fixed_slots(v);
        if !self.slab.is_null() {
            crate::heap_read::trace_property_suffix(self, v);
        }
    }

    // Image relocation visits the slab separately. The collector includes
    // the local inline tail after either fixed-field callback.
    const IMAGE_SLOTS: Option<fn(&mut Self, &mut BodyTracer<'_>)> = Some(Self::trace_fixed_slots);

    const WORD_TRACE: Option<WordTrace<Self>> =
        Some(WordTrace::initialized(Value::trace_tagged_slot));

    /// The pending payload has no in-object tail yet: its slot values are
    /// the allocation caller's rooted buffer, copied in by the initializer.
    fn trace_pending_slots_safe(&mut self, v: &mut BodyTracer<'_>) {
        self.trace_fixed_slots(v);
    }

    const SNAPSHOT_HANDLES: bool = true;
    const CONCURRENT_MARKING: bool = true;

    // The owner also scans an external suffix during evacuation. Only a
    // self-contained copy can finish through the read-only snapshot.
    const COPY_SNAPSHOT: Option<fn(&otter_gc::trace::ConcurrentSnapshot<'_, Self>) -> bool> =
        Some(|snapshot| {
            snapshot
                .handle(otter_gc::gc_field!(ObjectBody, slab))
                .is_null()
        });

    /// The three fixed edges and the entire initialized bank belong to
    /// this cell. A concurrent walk never follows foreign metadata to
    /// discover its length. The suffix slab visits its own words.
    fn trace_concurrent_snapshot(
        snapshot: otter_gc::trace::ConcurrentSnapshot<'_, Self>,
        visit: &mut otter_gc::raw::ConcurrentSlotVisitor<'_>,
    ) -> bool {
        use otter_gc::gc_field;
        visit(snapshot.handle(gc_field!(ObjectBody, shape)));
        visit(snapshot.handle(gc_field!(ObjectBody, slab)));
        visit(snapshot.handle(gc_field!(ObjectBody, exotic).then(gc_field!(ExoticSlot, handle))));
        snapshot.initialized_words(|bits| Value::trace_concurrent_bits(bits, visit))
    }
}

/// Heap-shared object handle.
///
/// A 4-byte compressed
/// [`otter_gc::Gc<ObjectBody>`]. The handle is `Copy + Eq + Hash`
/// (inherited from [`otter_gc::Gc`]); identity comparison is the
/// default `==`.
///
/// Every method that reads or mutates the body takes an explicit
/// `&otter_gc::GcHeap` (read) or `&mut otter_gc::GcHeap` (mutate).
/// There is no thread-local heap lookup in this module; per
/// every borrow path threads the heap.
pub type JsObject = otter_gc::Gc<ObjectBody>;

/// Keep the receiver live without publishing a pointer to the caller's slot.
/// Even an allocation that returns OOM may have moved the receiver.
#[inline]
pub(crate) fn with_rooted_receiver<R>(
    object: &mut JsObject,
    heap: &mut GcHeap,
    allocate: impl FnOnce(&mut GcHeap, &otter_gc::Local<'_, ObjectBody>) -> R,
) -> R {
    let scope = otter_gc::HandleScope::new(heap.handle_stack());
    let owner = scope.local(*object, heap);
    let result = allocate(heap, &owner);
    owner.store_into(heap, object);
    result
}

/// Borrow unpublished values exclusively for the allocating operation.
fn pending_roots(pending: &mut [Value]) -> impl FnMut(&mut otter_gc::BodyTracer<'_>) + '_ {
    move |visitor| {
        for value in pending.iter_mut() {
            value.trace_body(visitor);
        }
    }
}

/// Maximum prototype-chain hops a property lookup will follow.
pub const PROTO_CHAIN_HARD_CAP: usize = 1024;

/// Make sure `object` can hold `needed` string-keyed slots without growing.
///
/// Growth is the object model's one allocation point on the property-store
/// path, and it is deliberately separated from the store itself: the store
/// runs inside a payload borrow where the heap is unavailable, and an
/// allocation there could move the very object being written. Callers
/// reserve first, with their roots live, then mutate.
///
/// A no-op while the object still fits inline or inside its current slab,
/// which is every store except the one that crosses a capacity boundary.
///
/// # Errors
/// Propagates [`otter_gc::OutOfMemory`] from the slab allocation.
pub(crate) fn reserve_slot_capacity(
    object: &mut JsObject,
    heap: &mut otter_gc::GcHeap,
    needed: usize,
    pending: &mut [Value],
) -> Result<(), otter_gc::OutOfMemory> {
    reserve_slot_capacity_with_roots(object, heap, needed, &mut pending_roots(pending))
}

fn reserve_slot_capacity_with_roots(
    object: &mut JsObject,
    heap: &mut GcHeap,
    needed: usize,
    pending: &mut PendingRoots<'_>,
) -> Result<(), otter_gc::OutOfMemory> {
    // A materialized object appends per-slot metadata in lockstep with
    // the value it appends, so its meta table must keep pace with the
    // slab — including when the slab itself already has room.
    reserve_slot_meta_capacity(object, heap, needed, pending)?;
    let capacity = heap.read_payload(*object, ObjectBody::slab_capacity);
    if needed <= capacity {
        return Ok(());
    }
    // Double from the current capacity so a run of appends pays for growth
    // a logarithmic number of times, never per append.
    let grown = needed
        .max(capacity.saturating_mul(2))
        .max(DEFAULT_INLINE_CAPACITY * 2);
    let inline_capacity = heap.read_payload(*object, ObjectBody::inline_capacity);
    let suffix_capacity = grown - inline_capacity;
    let slab = with_rooted_receiver(object, heap, |heap, owner| {
        slot_slab::SlotInit::Grow(owner, inline_capacity).allocate(heap, suffix_capacity, pending)
    })?;
    let owner = *object;
    heap.store_with(owner, slab, (), |body, slab, ()| body.adopt_slab(slab));
    Ok(())
}

/// Make room for `needed` materialized per-slot metadata records.
///
/// A no-op for the shaped object that keeps its
/// attributes in the hidden class. The records are plain bits, so only
/// `object` and the caller's pending words need rooting.
///
/// # Errors
/// Propagates [`otter_gc::OutOfMemory`].
fn reserve_slot_meta_capacity(
    object: &mut JsObject,
    heap: &mut otter_gc::GcHeap,
    needed: usize,
    pending: &mut PendingRoots<'_>,
) -> Result<(), otter_gc::OutOfMemory> {
    let capacity = heap.read_payload(*object, |body| {
        body.slots_materialized()
            .then(|| body.meta_geometry().unwrap_or_default())
    });
    let Some((len, capacity)) = capacity else {
        return Ok(());
    };
    if needed <= capacity {
        return Ok(());
    }
    let grown = needed.max(capacity.saturating_mul(2)).max(4);
    // Copy directly from the forwarded receiver into the new table. Neither
    // a payload borrow nor a temporary vector needs to survive collection.
    let table = with_rooted_receiver(object, heap, |heap, owner| {
        heap.alloc_inline_units::<_, u8>(
            SlotMetaBody::new(grown, len),
            SlotMetaBody::trailing_bytes(grown),
            otter_gc::SitePlacement::Old,
            pending,
            |bytes, read| {
                if len != 0 {
                    read.read_local(owner, |body| {
                        body.with_slots(|slots| {
                            assert_eq!(slots.len(), len);
                            slots.copy_to(bytes);
                        })
                    })
                    .expect("live slot metadata");
                }
            },
        )
    })?;
    let owner = *object;
    let sidecar = heap.read_payload(owner, |body| body.exotic.get());
    debug_assert!(!sidecar.is_null(), "materialized slots imply a sidecar");
    heap.store_field(sidecar, table, |exotic| &mut exotic.slots);
    Ok(())
}

/// Register GC layouts that object allocation paths may publish without going
/// through `GcHeap::alloc<T>`.
pub fn register_gc_traceables(heap: &mut otter_gc::GcHeap) {
    use otter_gc::heap::SharedLayouts;
    static LAYOUTS: SharedLayouts = SharedLayouts::new(register_vm_layouts);
    // Every full collection of a VM heap applies JavaScript weak semantics
    // between strong marking and sweep, whatever triggered it.
    heap.set_post_mark_processor(crate::weak_refs::post_mark_processor);
    LAYOUTS.install(heap);
}

fn register_vm_layouts(heap: &mut otter_gc::GcHeap) {
    macro_rules! register {
        ($($body:ty,)*) => {$( heap.register_traceable::<$body>(); )*};
    }
    // Every GC body type this VM can allocate. Registering the whole set
    // up front rather than on first allocation is what lets a heap
    // describe objects it did not itself create — a restored image is
    // walked by type tag before anything has been allocated into it.
    // `every_allocated_type_tag_is_registered` fails if this list falls
    // behind the types a real build produces.
    heap.register_host_release::<crate::binary::array_buffer::LocalArrayBufferBodyGc>();
    heap.register_host_release::<crate::binary::array_buffer::SharedArrayBufferBodyGc>();
    heap.register_host_release::<crate::native_function::NativeFunctionBody>();
    heap.register_host_release::<crate::regexp::RegExpPatternBody>();
    heap.register_host_release::<crate::temporal::payload::TemporalBody>();
    heap.register_sever_restored::<ExoticSlots>();
    heap.register_host_release::<ExoticSlots>();
    heap.register_sever_restored::<crate::constructor_layout::ConstructorLayoutBody>();
    heap.register_sever_restored::<crate::array::ArrayExoticSlots>();
    heap.register_sever_restored::<crate::weak_refs::WeakRefBody>();
    heap.register_sever_restored::<crate::binary::typed_array::TypedArrayBodyGc>();
    heap.register_sever_restored::<crate::weak_refs::FinalizationRegistryBody>();
    register! {
        crate::array::ArrayBody,
        crate::array::elements::ElementSlabBody,
        crate::value_slab::ValueSlabBody,
        crate::bigint::gc_body::BigIntBody,
        crate::binary::data_view::DataViewBodyGc,
        crate::binary::typed_array::TypedArrayBodyGc,
        crate::bound_function::BoundFunctionBody,
        crate::class_constructor::ClassConstructorBody,
        crate::closure::JsClosureBody,
        crate::closure_construct::ClosureRareBody,
        crate::constructor_layout::ConstructorLayoutBody,
        crate::collections::MapBody,
        crate::collections::table::OrderedTableBody<crate::collections::MapEntry>,
        crate::collections::SetBody,
        crate::collections::table::OrderedTableBody<crate::collections::SetEntry>,
        crate::collections::WeakMapBody,
        crate::collections::WeakSetBody,
        crate::collections::weak_table::WeakTableBody<crate::collections::weak_table::MapKind>,
        crate::collections::weak_table::WeakTableBody<crate::collections::weak_table::SetKind>,
        crate::context::ContextBody,
        crate::eval_env::EvalExtensionBody,
        crate::generator::GeneratorBody,
        crate::generator::ParkedFrameBody,
        crate::intl::payload::IntlBody,
        crate::iterator_state::IteratorBody,
        crate::native_function::NativeFunctionBody,
        crate::promise::PromiseBody,
        crate::proxy::ProxyBodyGc,
        crate::proxy::PrivateSlotsBody,
        crate::regexp::JsRegExpBody,
        crate::string::gc_body::JsStringBody,
        crate::symbol::SymbolBody,
        crate::upvalue::UpvalueCellBody,
        ExoticSlots,
        SymbolPropsBody,
        SlotMetaBody,
        DictKeysBody,
        crate::array::ArrayExoticSlots,
        crate::weak_refs::FinalizationRegistryBody,
        crate::weak_refs::WeakRefBody,
        AccessorCellBody,
        ObjectBody,
        shape_body::ShapeBody,
        shape_keys::ShapeKeysBody,
        slot_slab::SlotSlabBody,
    }
}

/// Inputs for one complete physical prefix. Collecting allocations read
/// their rooted values after admission. Noncollecting placements consume
/// the inline prefix from a slice or a verified register list.
enum ObjectInit<'a> {
    Empty,
    PendingReceiver,
    Rooted(&'a [std::cell::Cell<Value>]),
    Inline(&'a [Value]),
    Registers(crate::literal_allocation::LiteralRegisters<'a>),
}

/// Opaque input to one shape-sized allocation.
#[doc(hidden)]
pub struct ObjectInput<'a>(ObjectInit<'a>);

impl SlabPayload for ObjectBody {
    type Slot = std::mem::MaybeUninit<u64>;
    type Input<'a, 'items: 'a> = ObjectInput<'a>;

    #[inline]
    fn word_count(&self) -> usize {
        self.inline_capacity()
    }

    #[inline]
    fn initialize_slab<'a, 'items: 'a>(
        &mut self,
        input: ObjectInput<'a>,
        _: otter_gc::InitRead<'_>,
        storage: &mut SlabWriter<'_, Self::Slot>,
    ) {
        self.debug_verify_field_layout();
        match input.0 {
            ObjectInit::Empty => {
                if self.slot_count() != 0 {
                    field_type::seed_undefined(self.shape);
                }
            }
            // Constructor placeholders must be traceable, but are not
            // observations of JS values. Only actual writes seed the fields.
            ObjectInit::PendingReceiver => {}
            ObjectInit::Rooted(values) => {
                storage.extend(values.iter().map(|v| v.get().to_abi_bits()))
            }
            ObjectInit::Inline(values) => {
                assert!(values.len() <= self.inline_capacity());
                storage.extend(values.iter().map(|v| v.to_abi_bits()));
            }
            ObjectInit::Registers(values) => storage.extend(values.iter().map(|v| v.to_abi_bits())),
        }
        storage.fill(Value::undefined().to_abi_bits());
    }
}

// An object cell ends exactly at the last inline word. The fixed body's
// internal alignment padding is never part of the traced tail.
const _: () = assert!(otter_gc::page::CELL_SIZE == size_of::<u64>());
const _: () = assert!(otter_gc::GcHeap::cell_bytes::<ObjectBody>(0) == 24);

/// An empty body with the prototype and inline layout of its shape.
pub(crate) fn empty_object_body(shape: ShapeHandle) -> ObjectBody {
    debug_assert_object_shape_handle(shape, "object allocation shape");
    ObjectBody {
        shape,
        slab: otter_gc::Gc::null(),
        exotic: ExoticSlot::null(),
    }
}

fn debug_assert_object_shape_handle(shape: ShapeHandle, context: &str) {
    debug_assert!(!shape.is_null(), "an object always has a shape ({context})");
    debug_assert_eq!(
        crate::heap_read::current_tag(shape.erase()),
        Some(shape_body::SHAPE_BODY_TYPE_TAG),
        "ObjectBody shape points at non-shape cell during {context}: shape={shape:?}"
    );
}

/// Allocate an ordinary object body in the young generation (old when the
/// heap tenures), reserving its in-object slots.
fn alloc_object_body_with_roots(
    heap: &mut GcHeap,
    body: ObjectBody,
    external_visit: &mut PendingRoots<'_>,
) -> Result<JsObject, otter_gc::OutOfMemory> {
    heap.alloc_inline_storage_at_site(
        body,
        otter_gc::SitePlacement::Young(0),
        external_visit,
        ObjectInput(ObjectInit::Empty),
    )
}

/// Allocate an ordinary object body directly in old space.
fn alloc_object_body_old(
    heap: &mut GcHeap,
    body: ObjectBody,
) -> Result<JsObject, otter_gc::OutOfMemory> {
    heap.alloc_old_inline_storage(body, &mut |_| {}, ObjectInput(ObjectInit::Empty))
}

/// Allocate an old-space object for raw GC fixtures.
///
/// Production VM allocation paths must use stack/runtime/native root contracts.
#[cfg(test)]
pub(crate) fn alloc_object_old_for_fixture(
    heap: &mut GcHeap,
) -> Result<JsObject, otter_gc::OutOfMemory> {
    let root = fixture_root_shape(heap)?;
    alloc_object_body_old(heap, empty_object_body(root))
}

/// The heap's `null`-prototype root for raw GC fixtures, created and
/// installed on a heap no interpreter owns.
#[cfg(test)]
pub(crate) fn fixture_root_shape(heap: &mut GcHeap) -> Result<ShapeHandle, otter_gc::OutOfMemory> {
    if crate::isolate_names::IsolateNames::get(heap).is_none() {
        let _facade = ShapeRuntime::new(heap)?;
    }
    Ok(shape_body::null_root(heap))
}

/// A raw heap for fixtures that run heap-only VM code without an
/// interpreter: it carries the `null`-prototype root that code allocates on.
#[cfg(test)]
pub(crate) fn fixture_heap() -> GcHeap {
    let mut heap = GcHeap::new().expect("heap");
    fixture_root_shape(&mut heap).expect("null-prototype root");
    heap
}

#[cfg(test)]
pub(crate) fn intern_fixture_key<'a>(heap: &mut GcHeap, name: &'a str) -> AtomizedPropertyKey<'a> {
    let atom = crate::isolate_names::names_mut(heap).intern(name);
    AtomizedPropertyKey::new(crate::property_atom::PropertyAtom::new(atom), name)
}

/// An empty `null`-prototype object for GC fixtures, on a heap with or
/// without an interpreter.
#[cfg(test)]
pub(crate) fn alloc_fixture_object_with_roots(
    heap: &mut GcHeap,
    external_visit: &mut PendingRoots<'_>,
) -> Result<JsObject, otter_gc::OutOfMemory> {
    let root = fixture_root_shape(heap)?;
    alloc_object_with_roots(heap, root, external_visit)
}

/// Allocate an empty object directly in non-moving old space.
///
/// For permanent singleton roots — the realm global object — that live for
/// the whole isolate. Pinning them in old space keeps every handle stable
/// across young scavenges and avoids copying a large, long-lived object on
/// every minor collection. The empty body holds no GC edges, so no caller
/// roots are required across the allocation.
pub(crate) fn alloc_object_old(
    heap: &mut GcHeap,
    root: ShapeHandle,
) -> Result<JsObject, otter_gc::OutOfMemory> {
    alloc_object_body_old(heap, empty_object_body(root))
}

/// Allocate a fresh empty object of `root`'s lineage — whose prototype the
/// root fixes — through the young-generation allocation path.
///
/// Callers must provide every stack/register root the scavenger may need to
/// rewrite if allocation triggers a minor collection.
pub(crate) fn alloc_object_with_roots(
    heap: &mut GcHeap,
    root: ShapeHandle,
    external_visit: &mut PendingRoots<'_>,
) -> Result<JsObject, otter_gc::OutOfMemory> {
    alloc_object_body_with_roots(heap, empty_object_body(root), external_visit)
}

/// Allocate a fresh empty dictionary-mode object with a `null` prototype:
/// the heap-only allocation, for callers without a shape runtime to take
/// transitions through.
pub(crate) fn alloc_dictionary_object_with_roots(
    heap: &mut GcHeap,
    external_visit: &mut PendingRoots<'_>,
) -> Result<JsObject, otter_gc::OutOfMemory> {
    let shape = shape_body::dictionary_of(shape_body::null_root(heap));
    alloc_object_with_roots(heap, shape, external_visit)
}

/// Allocate a non-extensible property bag directly in its final shape.
/// Shape preparation and object allocation share the same pending roots.
pub(crate) fn alloc_non_extensible_dictionary(
    heap: &mut GcHeap,
    external_visit: &mut PendingRoots<'_>,
) -> Result<JsObject, otter_gc::OutOfMemory> {
    let source = shape_body::dictionary_of(shape_body::null_root(heap));
    let target = shape_body::state_of(source).with_extensible(false);
    let shape = state_transition::prepare_state_shape(heap, source, target, external_visit)?;
    alloc_object_with_roots(heap, shape, external_visit)
}

/// Allocate a fresh object using exactly its hidden class's inline capacity.
/// Counted fields are initialized before publication; overflow is suffix-only.
pub(crate) fn alloc_object_with_shape_roots(
    heap: &mut GcHeap,
    shape: ShapeHandle,
    external_visit: &mut PendingRoots<'_>,
) -> Result<JsObject, otter_gc::OutOfMemory> {
    let count = shape_property_count(shape, heap) as usize;
    allocate_shape_slots(
        heap,
        shape,
        count,
        &mut [],
        otter_gc::SitePlacement::Young(0),
        external_visit,
    )
}

/// Allocate a fresh shaped object whose complete data-slot prefix is installed
/// before the object becomes reachable.
///
/// Values that fit the in-object capacity are copied into the young object's
/// own slots. Wider objects first allocate an old-space slab with its
/// collector-rewritten values already in the trailing words, then publish the
/// object that owns that slab. In either case no empty property is exposed and
/// no later per-property mutator store is required.
pub(crate) fn alloc_object_with_shape_and_values_roots(
    heap: &mut GcHeap,
    shape: ShapeHandle,
    values: &mut [Value],
    placement: otter_gc::SitePlacement,
    external_visit: &mut PendingRoots<'_>,
) -> Result<JsObject, otter_gc::OutOfMemory> {
    debug_assert_eq!(
        shape_property_count(shape, heap) as usize,
        values.len(),
        "shape slot count and initialization values diverged"
    );

    allocate_shape_slots(heap, shape, values.len(), values, placement, external_visit)
}

/// The shape fixes the number of visible fields. A missing initializer
/// supplies undefined without creating or tracing an intermediate buffer.
fn allocate_shape_slots(
    heap: &mut GcHeap,
    mut shape: ShapeHandle,
    count: usize,
    values: &mut [Value],
    placement: otter_gc::SitePlacement,
    external_visit: &mut PendingRoots<'_>,
) -> Result<JsObject, otter_gc::OutOfMemory> {
    debug_assert!(values.is_empty() || values.len() == count);
    let capacity = shape_body::inline_capacity_of(shape);
    let slab = if count <= capacity {
        slot_slab::SlotSlabHandle::null()
    } else {
        let (inline, tail) = values.split_at_mut(capacity.min(values.len()));
        let mut visit = |visitor: &mut otter_gc::BodyTracer<'_>| {
            external_visit(visitor);
            visitor.handle(&mut shape);
            for value in &mut *inline {
                value.trace_body(visitor);
            }
        };
        slot_slab::alloc_slot_slab_with_values(heap, count - capacity, tail, &mut visit)?
    };
    let mut body = empty_object_body(shape);
    body.slab = slab;
    // The tail borrow ended. The collector and initializer share a
    // single slice of cells, with no second buffer or raw slice traversal.
    let values = std::cell::Cell::from_mut(values).as_slice_of_cells();
    let mut visit = |visitor: &mut otter_gc::BodyTracer<'_>| {
        external_visit(visitor);
        visitor.handle(&mut shape);
        for value in values {
            Value::trace_body_cell(value, visitor);
        }
    };
    let object = heap.alloc_inline_storage_at_site(
        body,
        placement,
        &mut visit,
        ObjectInput(ObjectInit::Rooted(values)),
    )?;
    // Admission rewrites the entire source, including overflow fields.
    field_type::seed(heap, shape, count, |slot| {
        values
            .get(slot as usize)
            .map_or_else(Value::undefined, std::cell::Cell::get)
    });
    Ok(object)
}

/// Place an ordinary object wholly inside a reserved nursery group.
/// Observe every field unless its shape has already been generalized.
pub(crate) fn place_inline_object(
    carve: &mut otter_gc::CellCarve<'_>,
    body: ObjectBody,
    values: &[Value],
    observe_fields: bool,
) -> JsObject {
    let shape = body.shape;
    debug_assert_eq!(shape_body::property_count_of(shape) as usize, values.len());
    debug_assert!(values.len() <= body.inline_capacity());
    let object = carve.place_inline_storage(body, ObjectInput(ObjectInit::Inline(values)));
    if observe_fields {
        field_type::seed(carve.heap(), shape, values.len(), |slot| {
            values[slot as usize]
        });
    }
    object
}

/// Allocate a fresh empty object for diagnostic delivery after the
/// heap cap has already fired.
///
/// This uses [`otter_gc::GcHeap::alloc_diagnostic_inline_storage`] so the VM
/// can throw a catchable `RangeError` for an allocation failure instead of
/// immediately losing the error object to the same cap.
///
/// # Errors
///
/// Surfaces cage exhaustion; heap-cap exhaustion is intentionally
/// bypassed for this diagnostic object only.
///
/// # Spec
///
/// - <https://tc39.es/ecma262/#sec-error-objects>
pub(crate) fn alloc_diagnostic_object(
    heap: &mut GcHeap,
    root: ShapeHandle,
) -> Result<JsObject, otter_gc::OutOfMemory> {
    heap.alloc_diagnostic_inline_storage(empty_object_body(root), ObjectInput(ObjectInit::Empty))
}

/// Prepare an opaque host shape and publish its sidecar together with the
/// object. During shape preparation the payload is a pending root. After
/// that, each allocation traces and barriers its own complete pending body.
fn alloc_host_body(
    heap: &mut GcHeap,
    source: ShapeHandle,
    mut data: HostData,
    external_visit: &mut PendingRoots<'_>,
) -> Result<JsObject, otter_gc::OutOfMemory> {
    let state = shape_body::state_of(source).with_lookup(LookupFact::HostLookup, true);
    let shape = state_transition::prepare_state_shape(heap, source, state, &mut |visitor| {
        external_visit(visitor);
        if let HostData::Traced(data) = &mut data {
            data.trace_gc_slots(visitor);
        }
    })?;
    let scope = otter_gc::HandleScope::new(heap.handle_stack());
    let shape = scope.local(shape, heap);
    let mut exotic = ExoticSlots {
        host_data: Some(data),
        ..Default::default()
    };
    if state.is_dictionary() {
        exotic.dictionary_layout = 1;
        exotic.dictionary_shape_id = next_shape_id();
    }
    let sidecar = scope.local(
        heap.alloc_variable_with_roots(exotic, 0, external_visit)?,
        heap,
    );
    let mut body = ObjectBody {
        shape: ShapeHandle::null(),
        slab: otter_gc::Gc::null(),
        exotic: ExoticSlot::null(),
    };
    shape.store_into(heap, &mut body.shape);
    sidecar.store_into(heap, &mut body.exotic.handle);
    assert!(
        shape_body::state_of(body.shape).is_opaque(),
        "host shape prepared before allocation"
    );
    let result = alloc_object_body_with_roots(heap, body, external_visit);
    if result.is_err() {
        // An unpublished native payload must be released on allocation
        // failure, even if the sidecar itself survives until a later sweep.
        sidecar
            .borrow_mut(heap)
            .clear_optional(otter_gc::gc_field!(ExoticSlots, host_data));
    }
    result
}

/// Allocate a fresh dictionary host-data object for heap fixtures.
#[cfg(test)]
pub(crate) fn alloc_host_object_with_roots<T: HostObjectData>(
    heap: &mut GcHeap,
    data: T,
    external_visit: &mut PendingRoots<'_>,
) -> Result<JsObject, otter_gc::OutOfMemory> {
    let shape = shape_body::dictionary_of(fixture_root_shape(heap)?);
    alloc_host_object_with_shape_roots(heap, shape, data, external_visit)
}

/// Allocate a fresh host-data object with the root hidden class installed.
/// This payload cannot own untraced JavaScript references.
pub(crate) fn alloc_host_object_with_shape_roots<T: HostObjectData>(
    heap: &mut GcHeap,
    shape: ShapeHandle,
    data: T,
    external_visit: &mut PendingRoots<'_>,
) -> Result<JsObject, otter_gc::OutOfMemory> {
    let record = ErasedPageKey::reserve::<ExoticSlots, _>(heap, data);
    alloc_host_body(heap, shape, HostData::Paged(record), external_visit)
        .inspect_err(|_| record.release(heap.host_refs_mut()))
}

/// Allocate a fresh host object whose payload explicitly traces JavaScript
/// references through [`HostValueSlot`] fields.
pub(crate) fn alloc_traced_host_object_with_shape_roots<T: TracedHostObjectData>(
    heap: &mut GcHeap,
    shape: ShapeHandle,
    data: T,
    external_visit: &mut PendingRoots<'_>,
) -> Result<JsObject, otter_gc::OutOfMemory> {
    alloc_host_body(
        heap,
        shape,
        HostData::Traced(Box::new(Traced(data))),
        external_visit,
    )
}

/// Mark an object as an ECMA-262 §10.4.4 arguments-exotic object so
/// reflective probes (`Object.prototype.toString.call(arguments)`)
/// emit the spec `"Arguments"` builtin tag per §20.1.3.6 step 14.b.
/// Called from `arguments_object::initialize_{mapped,unmapped}` after
/// the body's slot table is set up.
pub fn mark_as_arguments_object(
    obj: &mut JsObject,
    heap: &mut otter_gc::GcHeap,
) -> Result<(), otter_gc::OutOfMemory> {
    with_exotic(obj, heap, (), |slots, ()| {
        slots.set_brand(ExoticBrand::Arguments, true);
    })
}

/// `true` when the object was tagged as an arguments-exotic body by
/// [`mark_as_arguments_object`]. Reads the body slot through the GC
/// `read_payload` accessor so callers do not have to expose
/// [`ObjectBody`]'s internals.
#[must_use]
pub fn is_arguments_object(obj: JsObject, heap: &otter_gc::GcHeap) -> bool {
    heap.read_payload(obj, |body| body.is_arguments_object())
}

/// Snapshot for the apply/spread argv fast path: the current shape and the
/// arity it encodes, provided the object is an arguments exotic with no
/// mapped parameter aliases and a live (non-null) shape holding the built
/// `argc + 3` slots: indices, `length`, `callee` and `@@iterator`.
#[must_use]
pub(crate) fn arguments_direct_snapshot(
    obj: JsObject,
    heap: &otter_gc::GcHeap,
) -> Option<(ShapeHandle, usize)> {
    heap.read_payload(obj, |body| {
        if !body.is_arguments_object() || body.has_host_data() {
            return None;
        }
        if body.is_dictionary() {
            return None;
        }
        let count = shape_body::shape_property_count(heap, body.shape) as usize;
        count.checked_sub(3).map(|argc| (body.shape, argc))
    })
}

/// Install the ParameterMap from the frame's original root. The context
/// stays in that slot throughout object, sidecar and shape allocation.
pub(crate) fn install_mapped_arguments(
    obj: &mut JsObject,
    heap: &mut GcHeap,
    mapped: MappedArguments<'_>,
) -> Result<(), otter_gc::OutOfMemory> {
    let MappedArguments { context, entries } = mapped;
    if entries.is_empty() {
        return Ok(());
    }
    ensure_exotic(obj, heap)?;
    // An arguments object built on the ParameterMap lineage already carries
    // the lookup fact.
    let current = state(*obj, heap);
    let target = current.with_lookup(LookupFact::MappedArguments, true);
    if target != current {
        state_transition::transition_state(obj, heap, target)?;
    }
    let scope = otter_gc::HandleScope::new(heap.handle_stack());
    let sidecar = scope.local(heap.read_payload(*obj, |body| body.exotic.get()), heap);
    // The sidecar traces the boxed field. Charge the edge to that owner.
    sidecar
        .borrow_mut(heap)
        .publish_root(&context, entries, (), |exotic, entries, ()| {
            let data = MappedArgumentsData {
                context: crate::context::ContextHandle::null(),
                entries,
            };
            assert!(exotic.host_data.is_none());
            let HostData::Traced(map) = exotic.host_data.insert(HostData::Traced(Box::new(data)))
            else {
                unreachable!()
            };
            &mut (map.as_mut() as &mut dyn Any)
                .downcast_mut::<MappedArgumentsData>()
                .expect("fresh ParameterMap")
                .context
        });
    Ok(())
}

#[inline]
fn mapped_argument_cell(body: &ObjectBody, key: &str) -> Option<MappedCell> {
    if !key.as_bytes().first().is_some_and(u8::is_ascii_digit) {
        return None;
    }
    body.with_exotic(|e| {
        let HostData::Traced(owner) = e.host_data.as_ref()? else {
            return None;
        };
        let data = (owner.as_ref() as &dyn Any).downcast_ref::<MappedArgumentsData>()?;
        let index = key_order::array_index_property_name(key)?;
        data.entries
            .iter()
            .find(|entry| entry.index == index)
            .map(|entry| (data.context, entry.slot))
    })?
}

fn remove_mapped_argument(body: &mut ObjectBody, key: &str) {
    body.try_edit_exotic(|exotic| {
        let Some(mapped) = exotic
            .host_data
            .as_mut()
            .and_then(HostData::traced_mut)
            .and_then(|data| (data as &mut dyn Any).downcast_mut::<MappedArgumentsData>())
        else {
            return;
        };
        let index = key_order::array_index_property_name(key);
        mapped.entries.retain(|entry| Some(entry.index) != index);
        if mapped.entries.is_empty() {
            exotic.host_data = None;
        }
    });
}

/// Only presence and flags survive descriptor preparation. The value comes
/// from the published slot word, not a pre-collection descriptor copy.
pub(crate) struct MappedDefine {
    accessor: bool,
    has_value: bool,
    freeze: bool,
}

impl From<&PartialPropertyDescriptor> for MappedDefine {
    fn from(descriptor: &PartialPropertyDescriptor) -> Self {
        Self {
            accessor: descriptor.is_accessor(),
            has_value: descriptor.value.is_some(),
            freeze: descriptor.writable == Some(false),
        }
    }
}

fn apply_mapped_arguments_partial_define(
    obj: &mut JsObject,
    heap: &mut otter_gc::GcHeap,
    key: &str,
    descriptor: MappedDefine,
    stored: Value,
    existing_offset: Option<u32>,
) {
    let mapped_cell = heap.read_payload(*obj, |body| mapped_argument_cell(body, key));
    let Some(cell) = mapped_cell else {
        return;
    };

    // §10.4.4.2 steps 5-6 — consult the partial descriptor:
    // only a present [[Value]] writes through the map, and only an
    // accessor or an explicit writable:false unmaps. If
    // writable:false is present without [[Value]], the unmapped own
    // data property must first capture the current parameter value.
    if descriptor.accessor {
        heap.edit_current(*obj, key, remove_mapped_argument);
        return;
    }

    if descriptor.has_value {
        mapped_write(heap, cell, stored);
    }

    if descriptor.freeze {
        if !descriptor.has_value {
            let current = mapped_read(heap, cell);
            let stored = current;
            if let Some(offset) = existing_offset {
                let is_data_slot = heap.read_payload(*obj, |body| {
                    ((offset as usize) < body_property_count(heap, body))
                        && !body.slot_attrs(heap, offset as usize).1
                });
                if is_data_slot {
                    write_layout_slot(obj, heap, offset as usize, stored);
                }
            }
        }
        heap.edit_current(*obj, key, remove_mapped_argument);
    }
}

/// Immutable semantic state of an object's exact hidden class.
#[must_use]
pub fn state(obj: JsObject, heap: &otter_gc::GcHeap) -> ShapeState {
    state_in(obj, heap)
}

/// [`state`] over any heap reader.
#[inline]
pub(crate) fn state_in(obj: JsObject, heap: &impl crate::heap_read::HeapRead) -> ShapeState {
    heap.read_payload(obj, ObjectBody::state)
}

// ---------- read accessors -----------------------------------------------

/// Number of own (string-keyed) properties.
///
/// # Spec
///
/// - <https://tc39.es/ecma262/#sec-ordinaryownpropertykeys>
#[must_use]
pub fn len(obj: JsObject, heap: &otter_gc::GcHeap) -> usize {
    heap.read_payload(obj, |body| {
        body_property_count(heap, body) - symbol_slots::shaped_symbol_count(heap, body)
    })
}

/// `true` when the object has no string-keyed own properties.
#[must_use]
pub fn is_empty(obj: JsObject, heap: &otter_gc::GcHeap) -> bool {
    len(obj, heap) == 0
}

/// Return the object's current hidden-class id.
#[must_use]
/// Slot-layout epoch of a dictionary-mode `obj`, or `None` when it is shaped,
/// was never in dictionary mode, or has saturated past any provable value.
/// See [`ObjectBody::dictionary_layout`].
pub(crate) fn dictionary_layout(
    obj: JsObject,
    heap: &impl crate::heap_read::HeapRead,
) -> Option<u32> {
    heap.read_payload(obj, |body| {
        let layout = body.dictionary_layout();
        (body.is_dictionary() && layout != 0 && layout != u32::MAX).then_some(layout)
    })
}

/// Mark `slot` of dictionary-mode `obj` as read directly by a compiled
/// slot-layout proof.
///
/// A proof captures [`dictionary_layout`] and then reads the slot's value
/// without re-checking its kind or attributes; redefining a watched slot
/// advances the layout epoch and so retires the proof. Returns `false` — and
/// the caller must not emit the proof — when `obj` is not in dictionary mode
/// or `slot` has no metadata record.
/// A deferred install supplies the baked atom and epoch so ownership is
/// revalidated in the same access that marks the slot.
pub(crate) fn watch_dictionary_slot(
    obj: JsObject,
    heap: &mut otter_gc::GcHeap,
    slot: u16,
    expected: Option<(AtomId, u32)>,
) -> bool {
    heap.edit_current(obj, (slot, expected), |body, (slot, expected)| {
        if !body.is_dictionary() || !body.slots_materialized() {
            return false;
        }
        if expected.is_some_and(|(atom, layout)| {
            body.dictionary_layout() != layout
                || body.dictionary_index_get(atom) != Some(u32::from(slot))
        }) {
            return false;
        }
        body.edit_slots(|table, bytes| {
            let index = usize::from(slot);
            let Some(mut entry) = table.get(bytes, index) else {
                return false;
            };
            if entry.is_accessor {
                return false;
            }
            entry.watched = true;
            table.set(bytes, index, entry);
            true
        })
    })
}

/// The proof of dictionary-mode `obj`'s current slot layout: a validity cell
/// retired when [`dictionary_layout`] advances or by
/// [`invalidate_dictionary_layout_proof`]. While it holds, every existing
/// key keeps its slot, kind and attributes. `None` when `obj` is shaped or
/// has no sidecar yet.
pub(crate) fn dictionary_layout_validity(
    obj: JsObject,
    heap: &otter_gc::GcHeap,
) -> Option<std::sync::Arc<prototype_validity::PrototypeValidity>> {
    heap.read_payload(obj, |body| {
        if !body.is_dictionary() {
            return None;
        }
        let identity = body.dictionary_shape_id();
        body.with_exotic(|exotic| exotic.watchpoints.layout_or_new(identity))
    })
}

/// [`dictionary_layout_validity`] when the proof already exists, creating
/// none: what a compilation reads.
pub(crate) fn current_dictionary_layout_validity(
    obj: JsObject,
    heap: &impl crate::heap_read::HeapRead,
) -> Option<std::sync::Arc<prototype_validity::PrototypeValidity>> {
    heap.read_payload(obj, |body| {
        if !body.is_dictionary() {
            return None;
        }
        body.with_exotic(|e| e.watchpoints.current_layout())?
    })
}

/// Retire the compiled proofs of `obj`'s slot layout without changing it:
/// a global lexical declaration now shadows one of the global object's
/// properties, which those proofs read as the binding.
pub(crate) fn invalidate_dictionary_layout_proof(obj: JsObject, heap: &otter_gc::GcHeap) {
    heap.read_payload(obj, |body| {
        body.with_exotic(|e| e.watchpoints.invalidate_layout());
    });
}

/// Check fast-cache eligibility and read the shape in a single borrow.
/// Eligible receivers always have a shaped layout.
#[inline]
pub(crate) fn cacheable_shape_id(obj: JsObject, heap: &otter_gc::GcHeap) -> Option<ShapeId> {
    heap.read_payload(obj, |body| {
        shape_cache::supports_fast_property_ic(body)
            .then(|| heap.read_payload(body.shape, shape_body::ShapeBody::id))
    })
}

pub(crate) fn shape_id(obj: JsObject, heap: &impl crate::heap_read::HeapRead) -> ShapeId {
    heap.read_payload(obj, |body| body_shape_id(heap, body))
}

/// Read the own data value at flat slot index `slot` (inline or overflow
/// storage). The caller must guarantee `slot` indexes a live data slot under
/// the object's current shape — JSON.stringify's fast path obtains the index
/// from [`Properties::enumerable_string_data_offsets`] and re-validates the
/// shape id per key before calling, so a structural mutation can never make
/// this read a stale slot.
pub(crate) fn data_value_at(obj: JsObject, heap: &otter_gc::GcHeap, slot: u16) -> Value {
    heap.read_payload(obj, |body| {
        let i = slot as usize;
        if i < body_property_count(heap, body) && !body.slot_attrs(heap, i).1 {
            body.data_value(heap, i)
        } else {
            Value::undefined()
        }
    })
}

fn body_shape_id(heap: &impl crate::heap_read::HeapRead, body: &ObjectBody) -> ShapeId {
    if !body.is_dictionary() {
        return heap.read_payload(body.shape, shape_body::ShapeBody::id);
    }
    body.dictionary_shape_id()
}

fn body_property_count(heap: &impl crate::heap_read::HeapRead, body: &ObjectBody) -> usize {
    if !body.is_dictionary() {
        return shape_body::shape_property_count(heap, body.shape) as usize;
    }
    body.dict_key_count()
}

fn body_offset_of_named_atom(
    heap: &impl crate::heap_read::HeapRead,
    body: &ObjectBody,
    atom: AtomId,
) -> Option<u32> {
    if body.is_dictionary() {
        return body.dictionary_index_get(atom);
    }
    debug_assert_object_shape_handle(body.shape, "property offset lookup");
    shape_body::shape_offset_of_atom(heap, body.shape, atom)
}

/// Number of own string-keyed properties recorded in a fast-mode
/// shape (`0` for a dictionary shape). Used to decide when an object should
/// normalize to dictionary storage.
pub(crate) fn shape_property_count(
    shape: ShapeHandle,
    heap: &impl crate::heap_read::HeapRead,
) -> u32 {
    shape_body::shape_property_count(heap, shape)
}

/// Maximum number of own properties an object keeps in fast
/// transition-shape storage when a property arrives through a keyed or
/// generic store, before it normalizes to dictionary mode. Objects filled
/// with computed keys are dictionaries in all but name; bounding their
/// transition chains keeps lookup and bulk addition O(1).
pub(crate) const MAX_FAST_PROPERTIES: u32 = 128;

/// Maximum number of own properties a *named* store (`o.x = v`) keeps in
/// fast storage. Named stores describe an object's fixed layout, as a
/// constructor building a large state object does, so they stay on shapes
/// (and shape ICs) up to this limit.
pub(crate) const MAX_NAMED_FAST_PROPERTIES: u32 = 1020;

/// Append a dictionary key, interned as `atom`. The caller pushes the matching slot
/// separately; the new offset is the pre-push length (slots and keys
/// stay aligned), and the caller must have reserved room in the key
/// table — growth allocates, and a payload borrow has no heap.
pub(super) fn dict_push_key(body: &mut ObjectBody, atom: AtomId) {
    body.edit_exotic(|exotic| {
        crate::heap_read::edit_table(exotic, KEYS, |table, units| table.push(units, atom))
            .expect("reserved dictionary keys");
    });
}

#[cfg(test)]
pub(super) fn dict_clear_keys(body: &mut ObjectBody) {
    body.try_edit_exotic(|exotic| {
        crate::heap_read::edit_table(exotic, KEYS, DictKeysBody::clear);
    });
}

fn body_key_matches(
    heap: &otter_gc::GcHeap,
    body: &ObjectBody,
    offset: usize,
    key: AtomizedPropertyKey<'_>,
) -> bool {
    if let Some(symbol) = key.symbol_handle() {
        return !body.is_dictionary()
            && u32::try_from(offset).ok().is_some_and(|offset| {
                shape_body::shape_key_at_offset(heap, body.shape, offset)
                    .and_then(shape_body::ShapeKey::as_symbol)
                    == Some(symbol)
            });
    }
    let atom = key.atom().id();
    if !body.is_dictionary() {
        return u32::try_from(offset).ok().is_some_and(|offset| {
            shape_body::shape_offset_of_atom(heap, body.shape, atom) == Some(offset)
        });
    }
    body.with_dict_keys(|table| offset < table.len() && table.atom_at(offset) == atom)
        .unwrap_or(false)
}

/// `true` when hidden-class ICs may cache this object's string-keyed slots.
///
/// This excludes string exotic wrappers and objects that have taken delete-like
/// mutations reserved for future dictionary storage.
#[must_use]
pub(crate) fn supports_fast_property_ic(
    obj: JsObject,
    heap: &impl crate::heap_read::HeapRead,
) -> bool {
    heap.read_payload(obj, shape_cache::supports_fast_property_ic)
}

/// Whether `obj`'s own named slots are ordinary hidden-class storage, whatever
/// its `[[Prototype]]`.
#[must_use]
pub(crate) fn supports_fast_own_property_ic(obj: JsObject, heap: &otter_gc::GcHeap) -> bool {
    heap.read_payload(obj, shape_cache::supports_fast_own_property_ic)
}

/// Read an **own** property with an accessor short-circuit:
/// returns `Some(value)` for data slots, `Some(undefined)` for
/// accessor slots (callers that need to invoke the getter must
/// use [`lookup_own`] / [`get_own_descriptor`]).
#[must_use]
pub fn get_own(obj: JsObject, heap: &otter_gc::GcHeap, key: &str) -> Option<Value> {
    own_named_data(obj, heap, key).map(|slot| slot.value)
}

fn own_named_data(obj: JsObject, heap: &GcHeap, key: &str) -> Option<SlotData> {
    let atom = crate::isolate_names::names(heap).lookup(key);
    heap.read_payload(obj, |body| body.named_property(heap, key, atom))
}

/// Read a property, walking the prototype chain on miss.
/// Accessors collapse to `undefined` here for backward-compat
/// with construction-time call sites; the dispatch loop's
/// `LoadProperty` handler invokes accessors through [`lookup`]
/// instead.
///
/// # Spec
///
/// - <https://tc39.es/ecma262/#sec-ordinaryget>
#[must_use]
pub fn get(obj: JsObject, heap: &otter_gc::GcHeap, key: &str) -> Option<Value> {
    find_named_data(obj, heap, key).map(|slot| slot.value)
}

/// Probe for an own property (no proto-chain walk). The result
/// distinguishes data, accessor, and absent.
///
/// # Spec
///
/// - <https://tc39.es/ecma262/#sec-ordinarygetownproperty>
#[must_use]
pub fn lookup_own(obj: JsObject, heap: &otter_gc::GcHeap, key: &str) -> PropertyLookup {
    own_named_data(obj, heap, key).map_or(PropertyLookup::Absent, |slot| slot.to_lookup())
}

/// Interned and spelling-based IC probes share the same hit and width limit.
#[must_use]
pub(crate) fn lookup_own_slot(
    obj: JsObject,
    heap: &GcHeap,
    key: &str,
) -> (Option<AtomOwnPropertyHit>, PropertyLookup) {
    let atom = crate::isolate_names::names(heap).lookup(key);
    let key = AtomizedPropertyKey::new(crate::property_atom::PropertyAtom::new(atom), key);
    let result = lookup_own_atom(obj, heap, key);
    (result.hit, result.lookup)
}

/// Read the data value at a known own-slot offset without re-resolving the
/// key. Returns `None` when the offset is an accessor or out of range. Callers
/// must first confirm the object's [`shape_id`] still matches the one the slot
/// offset was captured under, so the offset still names the same key.
#[must_use]
pub(crate) fn data_slot_value_at(
    obj: JsObject,
    heap: &impl crate::heap_read::HeapRead,
    slot: u16,
) -> Option<Value> {
    heap.read_payload(obj, |body| {
        if slot as usize >= body_property_count(heap, body) {
            return None;
        }
        let index = slot as usize;
        (!body.slot_attrs(heap, index).1).then(|| body.data_value(heap, index))
    })
}

/// Atom-aware own-property probe for named property bytecodes.
#[must_use]
pub(crate) fn lookup_own_atom(
    obj: JsObject,
    heap: &impl crate::heap_read::HeapRead,
    key: AtomizedPropertyKey<'_>,
) -> AtomPropertyLookup {
    lookup_own_atom_with(obj, heap, key, |shape, atom| {
        shape_body::shape_slot_of_atom(heap, shape, atom)
    })
}

/// Whether a prototype on `obj`'s chain is in dictionary mode with storage
/// a hidden class can describe ([`dictionary_ordered_slot_attrs`]). Reads
/// only.
#[must_use]
pub(crate) fn chain_has_describable_dictionary_prototype(
    obj: JsObject,
    heap: &otter_gc::GcHeap,
) -> bool {
    let mut current = prototype(obj, heap);
    for _ in 0..PROTO_CHAIN_HARD_CAP {
        let Some(link) = current else {
            return false;
        };
        if heap.read_payload(link, dictionary_describable) {
            return true;
        }
        current = prototype(link, heap);
    }
    false
}

/// The own property `atom` names on a dictionary-mode object, read from its
/// key table.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum DictionaryOwn {
    /// The table lacks the key.
    Absent,
    /// Own data.
    Data(Value),
    /// An own accessor and its getter.
    Accessor(Option<Value>),
}

/// The own property `atom` names on the dictionary-mode `obj`; `None` for a
/// shaped object.
#[must_use]
pub(crate) fn lookup_dictionary_own(
    obj: JsObject,
    heap: &otter_gc::GcHeap,
    atom: crate::property_atom::AtomId,
) -> Option<DictionaryOwn> {
    heap.read_payload(obj, |body| {
        if !body.is_dictionary() {
            return None;
        }
        let Some(slot) = own_atom_slot(heap, body, atom) else {
            return Some(DictionaryOwn::Absent);
        };
        let data = body.slot_data(heap, slot);
        Some(match data.kind {
            SlotKind::Data => DictionaryOwn::Data(data.value),
            SlotKind::Accessor(pair) => DictionaryOwn::Accessor(pair.getter),
        })
    })
}

/// Ordinary `[[Get]]` of an interned key that own data answers along the
/// prototype chain: the first data property's
/// value, or `undefined` past a `null` prototype. `None` for an accessor, an
/// opaque lookup or a non-object prototype, which the full get owns. Reads
/// only; never allocates.
#[must_use]
pub(crate) fn get_data_atom(
    obj: JsObject,
    heap: &impl crate::heap_read::HeapRead,
    key: AtomizedPropertyKey<'_>,
) -> Option<Value> {
    let mut current = obj;
    for _ in 0..PROTO_CHAIN_HARD_CAP {
        if state_in(current, heap).is_opaque() {
            return None;
        }
        match lookup_own_atom(current, heap, key).lookup {
            PropertyLookup::Data { value, .. } => return Some(value),
            PropertyLookup::Absent => {}
            PropertyLookup::Accessor { .. } => return None,
        }
        match prototype_value_in(current, heap) {
            None => return Some(Value::undefined()),
            Some(prototype) => current = prototype.as_object()?,
        }
    }
    None
}

/// [`lookup_own_atom`] resolving a shaped object's slot and attributes for
/// an interned key through `slot_of`, which a caller may answer from a cache
/// of earlier walks: a shape's slots never change.
pub(crate) fn lookup_own_atom_with(
    obj: JsObject,
    heap: &impl crate::heap_read::HeapRead,
    key: AtomizedPropertyKey<'_>,
    slot_of: impl FnOnce(ShapeHandle, crate::property_atom::AtomId) -> Option<shape_body::ShapeSlot>,
) -> AtomPropertyLookup {
    heap.read_payload(obj, |body| {
        let Some(slot) = own_atom_slot_with(body, key.atom().id(), slot_of) else {
            let lookup = key
                .symbol_handle()
                .map_or(PropertyLookup::Absent, |symbol| {
                    heap.lookup_symbol_bank(body, symbol)
                });
            return AtomPropertyLookup { hit: None, lookup };
        };
        let lookup = body.property_data(heap, key.name(), slot).to_lookup();
        // Wider dictionary offsets remain valid but cannot be cached.
        let hit = u16::try_from(slot.offset)
            .ok()
            .map(|slot| AtomOwnPropertyHit {
                shape_id: body_shape_id(heap, body),
                shape: body.keyed_shape(),
                atom_id: key.atom().id(),
                slot,
                is_data: matches!(lookup, PropertyLookup::Data { .. }),
            });
        AtomPropertyLookup { hit, lookup }
    })
}

/// Resolve offset and attributes together while the same sidecar is borrowed.
#[inline]
pub(crate) fn own_atom_slot_with(
    body: &ObjectBody,
    atom: AtomId,
    slot_of: impl FnOnce(ShapeHandle, AtomId) -> Option<shape_body::ShapeSlot>,
) -> Option<shape_body::ShapeSlot> {
    if atom == AtomId::NONE {
        return None;
    }
    if body.is_dictionary() {
        // Dictionary symbols live exclusively in the separate symbol table.
        if !atom.is_string() {
            return None;
        }
        return body.with_exotic(|owner| {
            let index = crate::heap_read::read_table(owner, KEYS, |keys, words| {
                dictionary::Keys::new(keys, words).find(atom)
            })??;
            let meta = crate::heap_read::read_table(owner, METAS, |header, bytes| {
                Metas::new(header, bytes).get(index as usize)
            })
            .flatten()
            .expect("materialized descriptor");
            Some(shape_body::ShapeSlot {
                offset: index,
                flags: meta.flags,
                is_accessor: meta.is_accessor,
            })
        })?;
    }
    debug_assert_object_shape_handle(body.shape, "property offset lookup");
    slot_of(body.shape, atom)
}

#[inline]
fn own_atom_slot(heap: &GcHeap, body: &ObjectBody, atom: AtomId) -> Option<shape_body::ShapeSlot> {
    own_atom_slot_with(body, atom, |shape, atom| {
        shape_body::shape_slot_of_atom(heap, shape, atom)
    })
}

/// Load a cached own data slot after validating shape and atom guards.
#[must_use]
pub(crate) fn load_own_data_slot_atom(
    obj: JsObject,
    heap: &otter_gc::GcHeap,
    key: AtomizedPropertyKey<'_>,
    hit: AtomOwnPropertyHit,
) -> Option<Value> {
    heap.read_payload(obj, |body| {
        // A shaped object's handle plus the shape's never-reused id prove the
        // identical layout (the handle alone could name a later shape in a
        // collected shape's cell); no key compare. The shape also fixes the
        // slot, so the cached `slot` is valid. Dictionary mode (null handle)
        // reuses a per-object shape id that does not bump on every slot
        // mutation, so it still confirms the id and the key by name.
        let shaped = !body.is_dictionary();
        let shape_ok = if shaped {
            shaped_hit_matches(body.shape, &hit)
        } else {
            body_shape_id(heap, body) == hit.shape_id
        };
        if !shape_ok || key.atom().id() != hit.atom_id {
            return None;
        }
        let offset = hit.slot as usize;
        if !shaped && !body_key_matches(heap, body, offset, key) {
            return None;
        }
        debug_assert!(
            body_key_matches(heap, body, offset, key),
            "shape-id hit resolved to a slot whose key differs from the request"
        );
        // Use the same immutable ordinary-state proof as generated named loads. Symbol
        // and native-call sidecars preserve shape-derived slot semantics;
        // opaque host/mapped/String state does not.
        // A matching fast shape fixes the slot kind and bounds, so neither
        // per-slot attributes nor the property count need consulting.
        //
        // Accessor-ness is part of the shape, and `hit.is_data` was recorded
        // against this very shape handle, so a matched shape cannot have turned the slot into an accessor. Asserting
        // that keeps the release hit off the shape body entirely.
        if shaped && hit.is_data && !body.chain_link_opaque() {
            debug_assert!(
                !body.slot_attrs(heap, offset).1,
                "shape-matched data hit resolved to an accessor slot"
            );
            debug_assert!(offset < body_property_count(heap, body));
            return Some(body.data_value(heap, offset));
        }
        if let Some(cell) = mapped_argument_cell(body, key.name()) {
            return Some(mapped_read(heap, cell));
        }
        if offset >= body_property_count(heap, body) {
            return None;
        }
        if !body.slot_attrs(heap, offset).1 {
            Some(body.data_value(heap, offset))
        } else {
            None
        }
    })
}

/// Whether a live object's `shape` is the one a cached `hit` was recorded
/// under: the handle for the fast reject, then the id, since hidden classes
/// are collectable and a later shape may occupy a collected one's cell.
#[inline]
fn shaped_hit_matches(shape: ShapeHandle, hit: &AtomOwnPropertyHit) -> bool {
    shape == hit.shape && shape_body::id_of(shape) == hit.shape_id
}

/// Read a data slot authorized by a live prototype validity proof.
/// No allocation or JavaScript may occur between checking the proof and reading.
pub(crate) fn load_proven_data_slot(obj: JsObject, heap: &GcHeap, slot: u16) -> Value {
    heap.read_resident(obj, |body| {
        load_resident_field(body, body.location_for_slot(usize::from(slot)))
    })
}

/// A matched shape or holder proof supplies the physical field. Inline words
/// use the extent already checked when reading the receiver's shape.
#[inline]
pub(crate) fn load_resident_field(
    body: &otter_gc::raw::Resident<'_, ObjectBody>,
    field: FieldLocation,
) -> Value {
    body.debug_verify_field_layout();
    debug_assert!((field.logical_slot(body.inline_capacity()) as usize) < body.slot_count());
    if field.is_inline() {
        debug_assert!((field.index() as usize) < body.inline_capacity());
        Value::from_abi_bits(body.load_word(field.index() as usize))
    } else {
        crate::heap_read::load_property_suffix(body, field.index() as usize)
    }
}

/// The getter of the accessor a proven own slot of `obj` holds.
pub(crate) fn load_proven_getter(obj: JsObject, heap: &GcHeap, slot: u16) -> Option<Value> {
    heap.read_payload(obj, |body| {
        read_accessor_cell(heap, body.data_value(heap, usize::from(slot))).0
    })
}

/// The value of the live own slot `obj`'s current layout stores at `field`,
/// or `None` when no slot of that layout sits there.
pub(crate) fn load_slot_at_field(
    obj: JsObject,
    heap: &impl crate::heap_read::HeapRead,
    field: FieldLocation,
) -> Option<Value> {
    heap.read_payload(obj, |body| {
        (0..body.slot_count())
            .find(|&index| body.data_location_for_slot(index) == field)
            .map(|index| body.data_value(heap, index))
    })
}

/// Write a writable own data slot whose receiver shape an IC handler already
/// matched. The shape fixes the slot's attributes and storage bank, so the
/// write needs no descriptor or key check; the generational barrier runs.
pub(crate) fn store_proven_data_slot(obj: JsObject, heap: &mut GcHeap, slot: u16, value: Value) {
    overwrite_slot(obj, heap, usize::from(slot), value);
}

/// Overwrite an existing writable field after the IC matched its exact
/// non-prototype shape. A null observer denotes an absorbing Top summary.
/// The pin ends before classification so the value can be the receiver.
#[inline]
pub(crate) fn store_cached_field(
    obj: JsObject,
    heap: &mut GcHeap,
    field: FieldLocation,
    owner: ShapeHandle,
    value: Value,
) {
    heap.store_with(obj, value, field.cache_key(), |body, value, key| {
        body.debug_verify_field_layout();
        debug_assert!(!body.state().is_prototype());
        body.write_field(FieldLocation::from_cache_key(key), value);
    });
    if !owner.is_null() {
        field_type::observe_owner(heap, owner, value);
    }
}

/// The IC matched the exact non-prototype parent and its chain proof.
/// Its direct child adds one data field and retains every earlier owner.
/// Check the live bank before publishing either edge. An inline field
/// needs no suffix lookup, even when this receiver already has a slab.
#[inline]
pub(crate) fn append_cached_field(
    obj: JsObject,
    heap: &mut GcHeap,
    child: ShapeHandle,
    field: FieldLocation,
    owner: ShapeHandle,
    value: Value,
) -> bool {
    if !field.is_inline()
        && !heap.read_payload(obj, |body| {
            !body.slab.is_null()
                && (field.index() as usize)
                    < crate::heap_read::property_suffix(body)
                        .read(slot_slab::SlotSlabBody::capacity)
        })
    {
        return false;
    }
    let previous = heap.store_with(
        obj,
        (child, value),
        field.cache_key(),
        |body, (child, value), key| {
            let field = FieldLocation::from_cache_key(key);
            debug_assert_eq!(body.shape, shape_body::parent_of(child));
            debug_assert_eq!(field, body.location_for_slot(body.slot_count()));
            debug_assert!(!body.state().is_prototype());
            body.write_field(field, value);
            std::mem::replace(&mut body.shape, child)
        },
    );
    shape_body::note_left(previous);
    // The value can refer back to the receiver with its new shape.
    if !owner.is_null() {
        field_type::observe_owner(heap, owner, value);
    }
    true
}

/// Probe for a property with full prototype-chain walk. Returns
/// the first hit's descriptor body; useful for the LoadProperty
/// dispatch path which needs to know whether to invoke a getter
/// at any depth.
///
/// # Spec
///
/// - <https://tc39.es/ecma262/#sec-ordinaryget>
#[must_use]
pub fn lookup(obj: JsObject, heap: &otter_gc::GcHeap, key: &str) -> PropertyLookup {
    find_named_data(obj, heap, key).map_or(PropertyLookup::Absent, |slot| slot.to_lookup())
}

fn find_named_data(obj: JsObject, heap: &GcHeap, key: &str) -> Option<SlotData> {
    let atom = crate::isolate_names::names(heap).lookup(key);
    find_property(obj, heap, |body| body.named_property(heap, key, atom))
}

/// Heap-only reads stop at the first own descriptor or non-ordinary link.
/// The receiver and up to PROTO_CHAIN_HARD_CAP parents are each borrowed once.
fn find_property(
    mut obj: JsObject,
    heap: &GcHeap,
    own: impl Fn(&ObjectBody) -> Option<SlotData>,
) -> Option<SlotData> {
    use std::ops::ControlFlow::{Break, Continue};
    for _ in 0..=PROTO_CHAIN_HARD_CAP {
        match heap.read_payload(obj, |body| {
            if let Some(slot) = own(body) {
                return Break(Some(slot));
            }
            match body.prototype() {
                ObjectPrototype::Object(parent) => Continue(parent),
                _ => Break(None),
            }
        }) {
            Continue(parent) => obj = parent,
            Break(result) => return result,
        }
    }
    None
}

/// Read the descriptor for an own property.
///
/// # Spec
///
/// - <https://tc39.es/ecma262/#sec-ordinarygetownproperty>
#[must_use]
pub fn get_own_descriptor(
    obj: JsObject,
    heap: &otter_gc::GcHeap,
    key: &str,
) -> Option<PropertyDescriptor> {
    own_named_data(obj, heap, key).map(|slot| slot.to_descriptor())
}

/// Borrow the current prototype, if any.
///
/// Returns `None` when the stored handle is [`otter_gc::Gc::null()`]
/// (the in-payload encoding for JS `null`).
#[must_use]
pub fn prototype(obj: JsObject, heap: &otter_gc::GcHeap) -> Option<JsObject> {
    prototype_in(obj, heap)
}

/// [`prototype`] over any heap reader.
#[inline]
pub(crate) fn prototype_in(
    obj: JsObject,
    heap: &impl crate::heap_read::HeapRead,
) -> Option<JsObject> {
    heap.read_payload(obj, |body| match &body.prototype() {
        ObjectPrototype::Object(proto) => Some(*proto),
        ObjectPrototype::Null | ObjectPrototype::Value(_) | ObjectPrototype::Proxy(_) => None,
    })
}

/// An empty ordinary instance with no internal slots or symbol descriptors.
pub(crate) fn is_empty_ordinary_child(
    obj: JsObject,
    prototype: JsObject,
    heap: &otter_gc::GcHeap,
) -> bool {
    heap.read_payload(obj, |body| {
        body.exotic.get().is_null()
            && !body.state().is_opaque()
            && shape_body::shape_property_count(heap, body.shape) == 0
            && matches!(body.prototype(), ObjectPrototype::Object(parent) if parent == prototype)
    })
}

/// Borrow the current prototype as a JS value, if any.
#[must_use]
pub fn prototype_value(obj: JsObject, heap: &otter_gc::GcHeap) -> Option<Value> {
    prototype_value_in(obj, heap)
}

/// [`prototype_value`] over any heap reader.
#[inline]
pub(crate) fn prototype_value_in(
    obj: JsObject,
    heap: &impl crate::heap_read::HeapRead,
) -> Option<Value> {
    heap.read_payload(obj, |body| body.prototype().as_value())
}

/// Read the parent and exclude constructor-backed receivers in one borrow.
/// A null prototype ends the walk. A missing result requires full dispatch
/// because the realm can supply a different prototype for a constructor.
#[inline]
pub(crate) fn instance_parent(obj: JsObject, heap: &GcHeap) -> Option<Value> {
    heap.read_payload(obj, |body| {
        body.constructor_native()
            .is_none()
            .then(|| body.prototype().as_value().unwrap_or_else(Value::null))
    })
}

/// `true` when `obj` has `target` somewhere in its prototype chain.
/// Used by `instanceof`.
///
/// # Spec
///
/// - <https://tc39.es/ecma262/#sec-ordinaryhasinstance>
#[must_use]
pub fn has_in_proto_chain(obj: JsObject, heap: &otter_gc::GcHeap, target: JsObject) -> bool {
    let mut current = prototype(obj, heap);
    let mut hops = 0;
    while let Some(proto) = current {
        if hops >= PROTO_CHAIN_HARD_CAP {
            return false;
        }
        hops += 1;
        if proto == target {
            return true;
        }
        current = prototype(proto, heap);
    }
    false
}

/// Look up by a [`JsString`] key. Convenience for dispatcher
/// sites that already hold the WTF-16 form.
#[must_use]
pub fn get_jsstring(obj: JsObject, heap: &otter_gc::GcHeap, key: JsString) -> Option<Value> {
    let spelling = key.to_key_spelling(heap);
    get(obj, heap, &spelling)
}

/// Look up an **own** symbol-keyed property.
#[must_use]
pub fn get_own_symbol(obj: JsObject, heap: &otter_gc::GcHeap, key: JsSymbol) -> Option<Value> {
    heap.read_payload(obj, |body| {
        symbol_slots::own_slot(heap, body, key).map(|(_, slot)| slot.value)
    })
}

/// Probe for an **own** symbol-keyed property descriptor body.
#[must_use]
pub fn lookup_own_symbol(obj: JsObject, heap: &otter_gc::GcHeap, key: JsSymbol) -> PropertyLookup {
    heap.read_payload(obj, |body| {
        symbol_slots::own_slot(heap, body, key)
            .map_or(PropertyLookup::Absent, |(_, slot)| slot.to_lookup())
    })
}

/// Whether `obj` has an own property keyed by the well-known symbol `tag`,
/// which every realm shares.
#[must_use]
pub(crate) fn has_own_well_known_symbol(
    obj: JsObject,
    heap: &otter_gc::GcHeap,
    tag: crate::symbol::WellKnown,
) -> bool {
    heap.read_payload(obj, |body| {
        symbol_slots::shaped_well_known(heap, body, tag).is_some()
            || body.with_symbol_props(heap, |entries| entries.well_known(heap, tag).is_some())
    })
}

/// `obj`'s own property keyed by the well-known symbol `tag`, which every
/// realm shares, found without the symbol's handle.
#[must_use]
pub(crate) fn lookup_own_well_known_symbol(
    obj: JsObject,
    heap: &otter_gc::GcHeap,
    tag: crate::symbol::WellKnown,
) -> PropertyLookup {
    heap.read_payload(obj, |body| {
        if let Some(slot) = symbol_slots::shaped_well_known(heap, body, tag) {
            return body.slot_data(heap, slot).to_lookup();
        }
        body.with_symbol_props(heap, |entries| {
            entries
                .well_known(heap, tag)
                .map_or(PropertyLookup::Absent, |slot| slot.to_lookup())
        })
    })
}

/// Return whether `obj` has an own symbol-keyed property.
///
/// This is the symbol-keyed counterpart to [`lookup_own`]'s
/// `PropertyLookup::Absent` probe and intentionally does not walk
/// the prototype chain.
#[must_use]
pub fn has_own_symbol(obj: JsObject, heap: &otter_gc::GcHeap, key: JsSymbol) -> bool {
    !matches!(lookup_own_symbol(obj, heap, key), PropertyLookup::Absent)
}

/// Look up a symbol-keyed property with prototype-chain walk.
#[must_use]
pub fn get_symbol(obj: JsObject, heap: &otter_gc::GcHeap, key: JsSymbol) -> Option<Value> {
    find_symbol_data(obj, heap, key).map(|slot| slot.value)
}

/// Symbol-keyed property lookup with prototype-chain walk.
#[must_use]
pub fn lookup_symbol(obj: JsObject, heap: &otter_gc::GcHeap, key: JsSymbol) -> PropertyLookup {
    find_symbol_data(obj, heap, key).map_or(PropertyLookup::Absent, |slot| slot.to_lookup())
}

fn find_symbol_data(obj: JsObject, heap: &GcHeap, key: JsSymbol) -> Option<SlotData> {
    find_property(obj, heap, |body| {
        symbol_slots::own_slot(heap, body, key).map(|(_, slot)| slot)
    })
}

/// Read the descriptor for an own symbol-keyed property.
#[must_use]
pub fn get_own_symbol_descriptor(
    obj: JsObject,
    heap: &otter_gc::GcHeap,
    key: JsSymbol,
) -> Option<PropertyDescriptor> {
    heap.read_payload(obj, |body| {
        symbol_slots::own_slot(heap, body, key).map(|(_, slot)| slot.to_descriptor())
    })
}

/// A native constructor has exactly one traced target. The constructor
/// capability belongs to the object and survives target replacement.
fn install_native(
    obj: &mut JsObject,
    heap: &mut GcHeap,
    native: NativeFunction,
    constructor: bool,
) -> Result<(), otter_gc::OutOfMemory> {
    let sidecar = heap.read_payload(*obj, |body| body.exotic.get());
    let install = |slots: &mut ExoticSlots, target, constructor: bool| {
        slots.call_native = target;
        if constructor {
            slots.set_brand(ExoticBrand::NativeConstructor, true);
        }
    };
    if !sidecar.is_null() {
        heap.store_with(sidecar, native.handle(), constructor, install);
        return Ok(());
    }
    let mut slots = ExoticSlots::default();
    install(&mut slots, native.handle(), constructor);
    install_exotic(obj, heap, slots, &mut |_| {})
}

/// Install the object's native target. An existing native constructor
/// uses this entry for both ordinary and constructing calls.
pub fn set_call_native(obj: &mut JsObject, heap: &mut GcHeap, native: NativeFunction) {
    install_native(obj, heap, native, false).expect("exotic sidecar");
}

/// Read the internal native `[[Call]]` slot.
#[must_use]
pub fn call_native(obj: JsObject, heap: &otter_gc::GcHeap) -> Option<NativeFunction> {
    heap.read_payload(obj, |body| body.call_native())
}

/// Store the internal native `[[Construct]]` slot for constructor-shaped
/// builtin objects. Current builtin constructor objects are callable
/// too, so this also installs the same callback as `[[Call]]`.
pub fn set_constructor_native(
    obj: &mut JsObject,
    heap: &mut otter_gc::GcHeap,
    native: NativeFunction,
) -> Result<(), otter_gc::OutOfMemory> {
    install_native(obj, heap, native, true)
}

/// Read the internal native `[[Construct]]` slot.
#[must_use]
pub fn constructor_native(obj: JsObject, heap: &otter_gc::GcHeap) -> Option<NativeFunction> {
    heap.read_payload(obj, |body| body.constructor_native())
}

/// Store the `[[BooleanData]]` internal slot for a Boolean wrapper.
pub fn set_boolean_data(
    obj: &mut JsObject,
    heap: &mut otter_gc::GcHeap,
    value: bool,
) -> Result<(), otter_gc::OutOfMemory> {
    with_exotic(obj, heap, value, |slots, value| {
        slots.boolean_data = value;
        slots.has_boolean_data = true;
    })
}

/// Read the `[[BooleanData]]` internal slot for a Boolean wrapper.
#[must_use]
pub fn boolean_data(obj: JsObject, heap: &otter_gc::GcHeap) -> Option<bool> {
    heap.read_payload(obj, |body| body.boolean_data())
}

/// Store the `[[NumberData]]` internal slot for a Number wrapper.
pub fn set_number_data(
    obj: &mut JsObject,
    heap: &mut otter_gc::GcHeap,
    value: NumberValue,
) -> Result<(), otter_gc::OutOfMemory> {
    with_exotic(obj, heap, value, |slots, value| {
        slots.number_data = Value::number(value);
    })
}

/// Read the `[[NumberData]]` internal slot for a Number wrapper.
#[must_use]
pub fn number_data(obj: JsObject, heap: &otter_gc::GcHeap) -> Option<NumberValue> {
    heap.read_payload(obj, |body| body.number_data())
}

/// Store the `[[StringData]]` internal slot for a String wrapper.
pub fn set_string_data(
    obj: &mut JsObject,
    heap: &mut GcHeap,
    value: JsString,
) -> Result<(), otter_gc::OutOfMemory> {
    let scope = otter_gc::HandleScope::new(heap.handle_stack());
    let pending = scope.local(value.handle(), heap);
    ensure_exotic(obj, heap)?;
    let target = state(*obj, heap).with_lookup(LookupFact::StringWrapper, true);
    state_transition::transition_state(obj, heap, target)?;
    let sidecar = scope.local(heap.read_payload(*obj, |body| body.exotic.get()), heap);
    sidecar.store_field(
        heap,
        &pending,
        otter_gc::gc_field!(ExoticSlots, string_data),
    );
    Ok(())
}

/// Read the `[[StringData]]` internal slot for a String wrapper.
#[must_use]
pub fn string_data(obj: JsObject, heap: &otter_gc::GcHeap) -> Option<JsString> {
    heap.read_payload(obj, ObjectBody::string_data)
        .map(|handle| JsString::from_handle(handle, heap))
}

/// Store the `[[SymbolData]]` internal slot for a Symbol wrapper.
pub fn set_symbol_data(
    obj: &mut JsObject,
    heap: &mut otter_gc::GcHeap,
    value: crate::symbol::JsSymbol,
) -> Result<(), otter_gc::OutOfMemory> {
    let scope = otter_gc::HandleScope::new(heap.handle_stack());
    let pending = scope.local(value.handle(), heap);
    ensure_exotic(obj, heap)?;
    let sidecar = scope.local(heap.read_payload(*obj, |body| body.exotic.get()), heap);
    sidecar.store_field(
        heap,
        &pending,
        otter_gc::gc_field!(ExoticSlots, symbol_data),
    );
    Ok(())
}

/// Read the `[[SymbolData]]` internal slot for a Symbol wrapper.
#[must_use]
pub fn symbol_data(obj: JsObject, heap: &otter_gc::GcHeap) -> Option<crate::symbol::JsSymbol> {
    heap.read_payload(obj, ObjectBody::symbol_data)
        .map(|handle| JsSymbol::from_handle(heap, handle))
}

/// Store the `[[BigIntData]]` internal slot for a BigInt wrapper.
pub fn set_bigint_data(
    obj: &mut JsObject,
    heap: &mut otter_gc::GcHeap,
    value: BigIntValue,
) -> Result<(), otter_gc::OutOfMemory> {
    let scope = otter_gc::HandleScope::new(heap.handle_stack());
    let pending = scope.local(value.handle(), heap);
    ensure_exotic(obj, heap)?;
    let sidecar = scope.local(heap.read_payload(*obj, |body| body.exotic.get()), heap);
    sidecar.store_field(
        heap,
        &pending,
        otter_gc::gc_field!(ExoticSlots, bigint_data),
    );
    Ok(())
}

/// Read the `[[BigIntData]]` internal slot for a BigInt wrapper.
#[must_use]
pub fn bigint_data(obj: JsObject, heap: &otter_gc::GcHeap) -> Option<BigIntValue> {
    heap.read_payload(obj, |body| body.bigint_data())
}

/// Store the `[[DateValue]]` internal slot for a Date instance.
/// Applies §21.4.1.6 TimeClip before writing.
pub fn set_date_data(obj: &mut JsObject, heap: &mut otter_gc::GcHeap, value: f64) {
    with_exotic(obj, heap, crate::date::time_clip(value), |slots, value| {
        slots.date_data = Value::double(value);
    })
    .expect("exotic sidecar");
}

/// Read the `[[DateValue]]` internal slot for a Date instance.
/// Returns `None` for non-Date objects so callers can detect a
/// receiver-brand mismatch (§21.4.1.1 `thisTimeValue` step 3).
#[must_use]
pub fn date_data(obj: JsObject, heap: &otter_gc::GcHeap) -> Option<f64> {
    heap.read_payload(obj, |body| body.date_data())
}

/// Mark an object as carrying the `[[ErrorData]]` internal slot
/// (§20.5) — set when an error constructor produces the instance.
pub fn set_error_data(
    obj: &mut JsObject,
    heap: &mut otter_gc::GcHeap,
) -> Result<(), otter_gc::OutOfMemory> {
    with_exotic(obj, heap, (), |slots, ()| {
        slots.set_brand(ExoticBrand::Error, true);
    })
}

/// `true` when the object has the `[[ErrorData]]` internal slot. Unlike
/// a prototype-chain probe this is exact: `Object.create(Error.prototype)`
/// returns `false`.
#[must_use]
pub fn has_error_data(obj: JsObject, heap: &otter_gc::GcHeap) -> bool {
    heap.read_payload(obj, |body| body.error_data())
}

/// The `stack` string rendered at the error's first `stack` read.
pub(crate) fn error_stack_string(obj: JsObject, heap: &otter_gc::GcHeap) -> Option<JsString> {
    heap.read_payload(obj, |body| body.with_exotic(|e| e.error_stack_string))
        .filter(|handle| !handle.is_null())
        .map(|handle| JsString::from_handle(handle, heap))
}

/// Keep the rendered `stack` string of an error that has a sidecar.
pub(crate) fn set_error_stack_string(obj: JsObject, heap: &mut otter_gc::GcHeap, stack: JsString) {
    let sidecar = heap.read_payload(obj, |body| body.exotic.get());
    heap.store_field(sidecar, stack.handle(), |exotic| {
        &mut exotic.error_stack_string
    });
}

/// `true` when the object carries captured stack frames.
#[must_use]
pub fn has_error_stack_frames(obj: JsObject, heap: &otter_gc::GcHeap) -> bool {
    heap.read_payload(obj, |body| body.has_error_stack_frames())
}

/// Tag an object as carrying the `[[IsRawJSON]]` internal slot
/// (§25.5.3 `JSON.rawJSON`).
///
/// # Errors
///
/// Preserves the actual sidecar allocation refusal before slot publication.
pub fn set_is_raw_json(
    obj: &mut JsObject,
    heap: &mut otter_gc::GcHeap,
    value: bool,
) -> Result<(), otter_gc::OutOfMemory> {
    with_exotic(obj, heap, value, |slots, value| {
        slots.set_brand(ExoticBrand::RawJson, value);
    })
}

/// `true` when `obj` carries the `[[IsRawJSON]]` internal slot.
#[must_use]
pub fn is_raw_json(obj: JsObject, heap: &otter_gc::GcHeap) -> bool {
    heap.read_payload(obj, |body| body.is_raw_json())
}

/// Borrow typed host data attached to `obj`.
///
/// The callback runs under an immutable object-payload borrow. Do not attempt
/// to re-enter object mutation from inside `f`.
pub fn with_host_data<T, R>(
    obj: JsObject,
    heap: &otter_gc::GcHeap,
    f: impl FnOnce(&T) -> R,
) -> Result<R, HostObjectError>
where
    T: Any,
{
    heap.read_payload(obj, |body| {
        body.with_exotic(|e| {
            let data = e.host_data.as_ref().ok_or(HostObjectError::Missing)?;
            data.payload(heap.host_refs())
                .downcast_ref::<T>()
                .map(f)
                .ok_or_else(|| HostObjectError::TypeMismatch {
                    expected: std::any::type_name::<T>(),
                    found: "<unknown host data>",
                })
        })
        .ok_or(HostObjectError::Missing)?
    })
}

/// Give a host object whose payload a snapshot restore severed a fresh
/// payload. `Ok(false)` when the object holds host data already (a built
/// realm), which stays as it is.
///
/// # Errors
/// [`HostObjectError::Missing`] when `obj` has no sidecar: it is not a host
/// object.
pub fn restore_host_data<T: Any>(
    obj: JsObject,
    heap: &mut otter_gc::GcHeap,
    data: T,
) -> Result<bool, HostObjectError> {
    struct Restored(ErasedPageKey);
    impl crate::heap_read::RootData for Restored {}
    let record = ErasedPageKey::reserve::<ExoticSlots, _>(heap, data);
    let installed = heap.edit_current(obj, Restored(record), |body, Restored(record)| {
        body.install_missing_host_data(HostData::Paged(record))
            .ok_or(HostObjectError::Missing)
    });
    if !matches!(installed, Ok(true)) {
        record.release(heap.host_refs_mut());
    }
    installed
}

/// A traced host slot belongs to the sidecar. Remembering only the JS
/// receiver would leave an old sidecar unvisited by a nursery collection.
pub(crate) fn store_host_value<T: TracedHostObjectData>(
    obj: JsObject,
    heap: &mut GcHeap,
    value: Value,
    select: impl FnOnce(&mut T) -> &mut HostValueSlot,
) -> Result<(), HostObjectError> {
    let owner = heap.read_payload(obj, |body| body.exotic.get());
    if owner.is_null() {
        return Err(HostObjectError::Missing);
    }
    struct Select<F>(F);
    impl<F> crate::heap_read::RootData for Select<F> {}
    heap.store_with(
        owner,
        value,
        Select(select),
        |sidecar, value, Select(select)| {
            let data = sidecar.host_data.as_mut().ok_or(HostObjectError::Missing)?;
            let Some(Traced(payload)) = data
                .traced_mut()
                .and_then(|owner| (owner as &mut dyn Any).downcast_mut::<Traced<T>>())
            else {
                return Err(HostObjectError::TypeMismatch {
                    expected: std::any::type_name::<T>(),
                    found: data.payload_name(),
                });
            };
            select(payload).replace(value);
            Ok(())
        },
    )
}

/// Mutably borrow typed host data attached to `obj`.
///
/// The callback runs under a mutable object-payload borrow. Native methods
/// should copy primitive results out before allocating new JS values.
pub fn with_host_data_mut<T, R>(
    obj: JsObject,
    heap: &mut otter_gc::GcHeap,
    f: impl FnOnce(&mut T) -> R,
) -> Result<R, HostObjectError>
where
    T: Any,
{
    if let Some(record) = heap.read_payload(obj, |body| {
        body.with_exotic(|e| match e.host_data {
            Some(HostData::Paged(record)) => Some(record),
            _ => None,
        })
        .flatten()
    }) {
        let found = record
            .get_mut(heap.host_refs_mut())
            .ok_or(HostObjectError::Missing)?;
        return found
            .downcast_mut::<T>()
            .map(f)
            .ok_or_else(|| HostObjectError::TypeMismatch {
                expected: std::any::type_name::<T>(),
                found: "<unknown host data>",
            });
    }
    struct HostEdit<F>(F);
    impl<F> crate::heap_read::RootData for HostEdit<F> {}
    heap.edit_current(obj, HostEdit(f), |body, HostEdit(f)| {
        body.try_edit_exotic(|e| {
            let data = e
                .host_data
                .as_mut()
                .and_then(HostData::traced_mut)
                .ok_or(HostObjectError::Missing)?;
            let typed = data.payload_mut().downcast_mut::<T>().ok_or_else(|| {
                HostObjectError::TypeMismatch {
                    expected: std::any::type_name::<T>(),
                    found: "<unknown host data>",
                }
            })?;
            Ok(f(typed))
        })
        .ok_or(HostObjectError::Missing)?
    })
}

/// Live module namespace. The phase selects the evaluation trigger and
/// visible names. Evaluation state and binding targets belong to the record.
#[derive(Debug)]
pub(crate) struct ModuleNamespaceData {
    /// The module's own environment object. Kept for GC reachability
    /// and as the fallback key source for unmodeled (host/builtin)
    /// modules that carry no ResolveExport table.
    env: HostValueSlot,
    /// Canonical URL of the module this namespace exposes. Used to look
    /// up the module's §16.2.1.6 ResolveExport table so re-exported and
    /// star-exported names resolve to the defining module's live env.
    module_url: std::sync::Arc<str>,
    deferred: bool,
}

impl ModuleNamespaceData {
    pub(crate) fn new(env: JsObject, module_url: std::sync::Arc<str>, deferred: bool) -> Self {
        Self {
            env: HostValueSlot::from_value(Value::object(env)),
            module_url,
            deferred,
        }
    }
}

impl TracedHostObjectData for ModuleNamespaceData {
    fn trace_gc_slots(&mut self, tracer: &mut HostDataTracer<'_>) {
        tracer.trace(&mut self.env);
    }

    fn visit_function_ids(&self, tracer: &mut HostCodeLivenessTracer<'_>) {
        tracer.trace(&self.env);
    }
}

/// Wrapped module environment when `obj` is a Module Namespace Exotic
/// Object, else `None`.
#[must_use]
pub(crate) fn module_namespace_env(obj: JsObject, heap: &otter_gc::GcHeap) -> Option<JsObject> {
    with_host_data::<ModuleNamespaceData, _>(obj, heap, |d| d.env.value().as_object())
        .ok()
        .flatten()
}

/// Stable identity and import phase, safe to retain across module evaluation.
#[must_use]
pub(crate) fn module_namespace(
    obj: JsObject,
    heap: &otter_gc::GcHeap,
) -> Option<(std::sync::Arc<str>, bool)> {
    with_host_data::<ModuleNamespaceData, _>(obj, heap, |d| (d.module_url.clone(), d.deferred)).ok()
}

/// Host-provided export names. The namespace orders the combined key set.
pub(crate) fn module_namespace_string_keys(env: JsObject, heap: &otter_gc::GcHeap) -> Vec<String> {
    with_properties(env, heap, |p| {
        p.enumerable_keys().map(str::to_owned).collect()
    })
}

/// The object's hidden class: a keyed shape, or its lineage's dictionary
/// shape in dictionary mode.
#[must_use]
pub(crate) fn shape(obj: JsObject, heap: &impl crate::heap_read::HeapRead) -> ShapeHandle {
    heap.read_payload(obj, ObjectBody::receiver_shape)
}

/// The hidden class that fixes the object's layout, or null in dictionary
/// mode. Caches and generated guards that prove a layout by shape identity
/// must name this, never the lineage's shared dictionary shape.
#[must_use]
pub(crate) fn keyed_shape(obj: JsObject, heap: &impl crate::heap_read::HeapRead) -> ShapeHandle {
    heap.read_payload(obj, ObjectBody::keyed_shape)
}

/// `true` when the object is in dictionary mode.
#[must_use]
pub(crate) fn is_dictionary(obj: JsObject, heap: &otter_gc::GcHeap) -> bool {
    heap.read_payload(obj, ObjectBody::is_dictionary)
}

/// Invariant check after a shape-advancing append: the hidden class must
/// record `(flags, is_accessor)` for the freshly appended slot at the new last
/// offset. A shaped object carries no per-slot metadata of its own, so the
/// shape is the sole attribute source and must own that offset. Dictionary-mode
/// objects are skipped. Debug-only.
#[cfg(debug_assertions)]
pub(crate) fn debug_assert_appended_shape_slot(obj: JsObject, heap: &otter_gc::GcHeap) {
    let shape = shape(obj, heap);
    if shape_body::is_dictionary_of(shape) {
        return;
    }
    heap.read_payload(obj, |body| {
        let Some(i) = body_property_count(heap, body).checked_sub(1) else {
            return;
        };
        if shape_body::shape_slot_attrs(heap, shape, i as u32).is_none() {
            panic!("shape missing attrs for appended slot {i}");
        }
    });
}

/// `[[IsExtensible]]` — `false` after [`prevent_extensions`] /
/// [`seal`] / [`freeze`].
///
/// # Spec
///
/// - <https://tc39.es/ecma262/#sec-ordinaryisextensible>
#[must_use]
pub fn is_extensible(obj: JsObject, heap: &otter_gc::GcHeap) -> bool {
    heap.read_payload(obj, |body| body.extensible())
}

/// `Object.isSealed(o)` — `true` when the object is non-extensible
/// and every own property is non-configurable.
///
/// # Spec
///
/// - <https://tc39.es/ecma262/#sec-testintegritylevel>
#[must_use]
pub fn is_sealed(obj: JsObject, heap: &otter_gc::GcHeap) -> bool {
    heap.read_payload(obj, |body| {
        if body.extensible() {
            return false;
        }
        if !(0..body_property_count(heap, body)).all(|i| {
            !body.slot_attrs(heap, i).0.configurable()
                || symbol_slots::is_private_slot(heap, body, i)
        }) {
            return false;
        }
        // §7.3.16 — symbol-keyed own properties count too (Private
        // Name carriers are not properties).
        body.with_symbol_props(heap, |entries| {
            entries.all_public(|flags, _| !flags.configurable())
        })
    })
}

/// `Object.isFrozen(o)` — `true` when the object is sealed and
/// every data slot is non-writable.
///
/// # Spec
///
/// - <https://tc39.es/ecma262/#sec-testintegritylevel>
#[must_use]
pub fn is_frozen(obj: JsObject, heap: &otter_gc::GcHeap) -> bool {
    heap.read_payload(obj, |body| {
        if body.extensible() {
            return false;
        }
        for i in 0..body_property_count(heap, body) {
            let (flags, is_accessor) = body.slot_attrs(heap, i);
            if symbol_slots::is_private_slot(heap, body, i) {
                continue;
            }
            if flags.configurable() {
                return false;
            }
            if !is_accessor && flags.writable() {
                return false;
            }
        }
        // §7.3.16 — symbol-keyed own properties count too (Private
        // Name carriers are not properties).
        body.with_symbol_props(heap, |entries| {
            entries.all_public(|flags, accessor| {
                !flags.configurable() && (accessor || !flags.writable())
            })
        })
    })
}

// ---------- mutation -----------------------------------------------------

/// Native callers supply arbitrary indices and may pass objects whose
/// descriptors changed after construction. Check before computing any
/// field address. No allocation or user code may intervene before access.
pub(crate) fn native_data_slot(obj: JsObject, heap: &GcHeap, index: usize, write: bool) -> bool {
    heap.read_payload(obj, |body| {
        if index >= body.slot_count()
            || body.is_dictionary()
            || body.state().is_opaque()
            || symbol_slots::is_private_slot(heap, body, index)
        {
            return false;
        }
        let (flags, accessor) = body.slot_attrs(heap, index);
        !accessor && (!write || flags.writable())
    })
}

/// Overwrite slot `index` of an object whose hidden class already names it.
pub(crate) fn write_layout_slot(
    obj: &mut JsObject,
    heap: &mut otter_gc::GcHeap,
    index: usize,
    value: Value,
) {
    overwrite_slot(*obj, heap, index, value);
}

fn overwrite_slot(obj: JsObject, heap: &mut GcHeap, index: usize, value: Value) {
    heap.store_with(obj, value, index, |body, value, index| {
        body.set_data_value(index, value)
    });
    field_type::observe_slot(heap, shape(obj, heap), index, value);
}

/// Read slot `index` of an object whose hidden class already names it.
pub(crate) fn layout_slot(obj: JsObject, heap: &otter_gc::GcHeap, index: usize) -> Value {
    heap.read_payload(obj, |body| body.data_value(heap, index))
}

/// The data-write half of ordinary `[[Set]]` after resolver selection.
///
/// Existing writable data keeps its attributes; an accessor or readonly data
/// rejects. A missing property receives default data attributes only when the
/// receiver is extensible. The receiver slot is refreshed across collection.
/// Allocation failure retains its actual cause independently from rejection.
///
/// # Spec
/// - <https://tc39.es/ecma262/#sec-ordinarysetwithowndescriptor>
pub fn ordinary_set_data_property(
    obj: &mut JsObject,
    heap: &mut GcHeap,
    key: &str,
    value: Value,
) -> Result<bool, otter_gc::OutOfMemory> {
    let atom = crate::isolate_names::names(heap).lookup(key);
    match heap.read_payload(*obj, |body| own_atom_slot(heap, body, atom)) {
        Some(slot) => Ok(assign_field(*obj, heap, key, slot, value)),
        None => append_string(obj, heap, key, atom, value),
    }
}

/// Ordinary data assignment with a previously prepared append shape.
/// The shape owns the slot index and is rooted by descriptor preparation.
pub(crate) fn ordinary_set_data_property_with_shape(
    obj: &mut JsObject,
    heap: &mut GcHeap,
    key: &str,
    value: Value,
    next_shape: ShapeHandle,
) -> Result<bool, otter_gc::OutOfMemory> {
    if !is_extensible(*obj, heap) {
        return Ok(false);
    }
    let mapped = MappedDefine {
        accessor: false,
        has_value: true,
        freeze: false,
    };
    publish_shaped(obj, heap, key, mapped, None, next_shape, value)?;
    Ok(true)
}

/// Head of the traced immutable capacity-root chain cached on `proto`.
#[must_use]
pub(crate) fn cached_instance_root(
    proto: JsObject,
    heap: &impl crate::heap_read::HeapRead,
) -> Option<ShapeHandle> {
    heap.read_payload(proto, |body| {
        body.with_exotic(|exotic| exotic.instance_root)
            .filter(|root| !root.is_null())
    })
}

/// Read the existing default-capacity shape without creating a root chain.
pub(crate) fn cached_empty_object_root(
    prototype: JsObject,
    heap: &impl crate::heap_read::HeapRead,
) -> Option<ShapeHandle> {
    shape_body::root_for_layout(
        cached_instance_root(prototype, heap)?,
        DEFAULT_INLINE_CAPACITY,
        ShapeState::ORDINARY,
    )
}

/// Cache `root` on the prototype `proto` for its instances; the sidecar may
/// be allocated, moving `proto`.
pub(crate) fn cache_instance_root(
    proto: &mut JsObject,
    heap: &mut GcHeap,
    root: ShapeHandle,
) -> Result<(), otter_gc::OutOfMemory> {
    let scope = otter_gc::HandleScope::new(heap.handle_stack());
    let root = scope.local(root, heap);
    ensure_exotic(proto, heap)?;
    let target = state(*proto, heap).with_prototype_role(true);
    state_transition::transition_state(proto, heap, target)?;
    let sidecar = scope.local(heap.read_payload(*proto, |body| body.exotic.get()), heap);
    sidecar.store_field(heap, &root, otter_gc::gc_field!(ExoticSlots, instance_root));
    Ok(())
}

/// What §10.1.2.1 OrdinarySetPrototypeOf decides before a prototype change.
#[derive(Debug, Clone)]
pub(crate) enum PrototypeChange {
    /// Step 4: the prototype already is `proto`.
    Unchanged,
    /// Steps 5 and 8: the object is non-extensible, or `proto`'s chain
    /// reaches the object.
    Rejected,
    /// The object's shape moves to `proto`'s lineage.
    To(ObjectPrototype),
}

/// §10.1.2.1 OrdinarySetPrototypeOf steps 4–8 for `obj` and `proto`
/// (`None` or a `null` value for `null`). A primitive `proto` is rejected;
/// callers raise the spec's `TypeError` for a `false` answer.
///
/// # Spec
///
/// - <https://tc39.es/ecma262/#sec-ordinarysetprototypeof>
pub(crate) fn prototype_change(
    obj: JsObject,
    heap: &otter_gc::GcHeap,
    proto: Option<Value>,
) -> PrototypeChange {
    let new_proto = match proto {
        None => ObjectPrototype::Null,
        Some(value) if value.is_null() => ObjectPrototype::Null,
        Some(value) => {
            if let Some(o) = value.as_object() {
                ObjectPrototype::Object(o)
            } else if let Some(p) = value.as_proxy() {
                ObjectPrototype::Proxy(p)
            } else if value.is_object_type() {
                ObjectPrototype::Value(value)
            } else {
                return PrototypeChange::Rejected;
            }
        }
    };
    // Step 4 — `SameValue(V, current) is true → return true`.
    let current = heap.read_payload(obj, |body| body.prototype());
    if prototype_same(&current, &new_proto) {
        return PrototypeChange::Unchanged;
    }
    // Step 5 — non-extensible objects reject any change.
    if !is_extensible(obj, heap) {
        return PrototypeChange::Rejected;
    }
    // Step 8 — walk the new chain; abort when a hop lands back on `obj`
    // (cycle) or strays past `PROTO_CHAIN_HARD_CAP` (a safety net for
    // adversarial inputs). Non-ordinary prototypes (Proxy / Value) end the
    // walk per step 8.c.i: their `[[GetPrototypeOf]]` is not
    // `OrdinaryGetPrototypeOf`.
    let mut cursor = new_proto.clone();
    let mut hops = 0usize;
    loop {
        match cursor {
            ObjectPrototype::Null => break,
            ObjectPrototype::Object(p) => {
                if p == obj || hops >= PROTO_CHAIN_HARD_CAP {
                    return PrototypeChange::Rejected;
                }
                hops += 1;
                cursor = heap.read_payload(p, |body| body.prototype());
            }
            ObjectPrototype::Proxy(_) | ObjectPrototype::Value(_) => break,
        }
    }
    PrototypeChange::To(new_proto)
}

/// Install `shape` — the object's layout replayed on a new prototype's
/// lineage, or that lineage's dictionary shape for a dictionary object —
/// completing a prototype change. A dictionary object takes a fresh
/// structural identity and slot-layout epoch, since its old identity named
/// the old prototype.
pub(crate) fn install_prototype_shape(object: JsObject, heap: &mut GcHeap, shape: ShapeHandle) {
    let retained = heap.store_with(object, shape, (), |body, shape, ()| {
        debug_assert_object_shape_handle(shape, "prototype change");
        let dictionary = body.is_dictionary();
        debug_assert_eq!(
            dictionary,
            shape_body::is_dictionary_of(shape),
            "a prototype change keeps the object's storage mode",
        );
        debug_assert!(
            dictionary || body.slot_count() == shape_body::property_count_of(shape) as usize,
            "a prototype change keeps the object's slots",
        );
        body.invalidate_prototype_proofs();
        assert_eq!(
            body.inline_capacity(),
            shape_body::inline_capacity_of(shape),
            "shape transition changed object footprint"
        );
        let retained = body.adopt_lineage(shape);
        if dictionary {
            body.enter_dictionary_mode_as(next_shape_id(), true);
        }
        retained
    });
    retained.observe(heap, object);
}

/// §10.1.2.1 OrdinarySetPrototypeOf without a shape runtime — for heap-only
/// installers. `None` or a `null` value detaches the chain; `false` is the
/// spec's rejection, which callers raise as a `TypeError`.
///
/// The object moves to the new prototype's lineage: an object with no keys
/// yet to its root, a dictionary object to its dictionary shape. With no
/// transition table to replay keys through, a keyed object normalizes to
/// dictionary storage; [`crate::Interpreter::set_ordinary_prototype`] keeps it
/// keyed.
///
/// # Spec
///
/// - <https://tc39.es/ecma262/#sec-ordinarysetprototypeof>
pub fn set_prototype_value(
    obj: &mut JsObject,
    heap: &mut GcHeap,
    proto: Option<Value>,
) -> Result<bool, otter_gc::OutOfMemory> {
    let new_proto = match prototype_change(*obj, heap, proto) {
        PrototypeChange::Unchanged => return Ok(true),
        PrototypeChange::Rejected => return Ok(false),
        PrototypeChange::To(prototype) => prototype,
    };
    let source = shape(*obj, heap);
    let target = shape_body::state_of(source).with_dictionary(false);
    let root = with_rooted_receiver(obj, heap, |heap, _| {
        heap_instance_root(
            new_proto,
            heap,
            shape_body::inline_capacity_of(source),
            target,
            &mut |_| {},
        )
    })?;
    if !shape_body::is_dictionary_of(source) && shape_body::property_count_of(source) == 0 {
        install_prototype_shape(*obj, heap, root);
    } else {
        let scope = otter_gc::HandleScope::new(heap.handle_stack());
        let dictionary = scope.local(shape_body::dictionary_of(root), heap);
        normalize_to_dictionary(obj, heap)?;
        let previous = shape(*obj, heap);
        let owner = scope.local(*obj, heap);
        owner
            .borrow_mut(heap)
            .publish_root(&dictionary, (), (), |body, (), ()| {
                body.enter_dictionary_mode_as(next_shape_id(), true);
                &mut body.shape
            });
        heap.read_payload(*obj, |body| body.retire_shape(previous));
    }
    Ok(true)
}

/// [`set_prototype_value`] for an ordinary object or `null` prototype.
pub fn set_prototype(
    obj: &mut JsObject,
    heap: &mut GcHeap,
    proto: Option<JsObject>,
) -> Result<bool, otter_gc::OutOfMemory> {
    set_prototype_value(obj, heap, proto.map(Value::object))
}

/// The root shape of objects created with the ordinary `prototype` (or
/// `null`) in a heap-only context. Explicit roots cover collecting allocation.
pub(crate) fn root_for_prototype(
    heap: &mut GcHeap,
    prototype: Option<JsObject>,
    state: ShapeState,
    external_visit: &mut PendingRoots<'_>,
) -> Result<ShapeHandle, otter_gc::OutOfMemory> {
    heap_instance_root(
        prototype.map_or(ObjectPrototype::Null, ObjectPrototype::Object),
        heap,
        DEFAULT_INLINE_CAPACITY,
        state,
        external_visit,
    )
}

/// The root shape of objects created with the prototype value `proto`
/// (`None` or `null` for none) in a heap-only context with explicit roots.
pub(crate) fn root_for_prototype_value(
    heap: &mut GcHeap,
    proto: Option<Value>,
    state: ShapeState,
    external_visit: &mut PendingRoots<'_>,
) -> Result<ShapeHandle, otter_gc::OutOfMemory> {
    heap_instance_root(
        object_prototype_of_value(proto),
        heap,
        DEFAULT_INLINE_CAPACITY,
        state,
        external_visit,
    )
}

/// The prototype value `proto` (`None`, `null` or `undefined` for none, else
/// an object value) as an object's `[[Prototype]]`.
pub(crate) fn object_prototype_of_value(proto: Option<Value>) -> ObjectPrototype {
    match proto {
        None => ObjectPrototype::Null,
        Some(value) if value.is_null() || value.is_undefined() => ObjectPrototype::Null,
        Some(value) => {
            if let Some(object) = value.as_object() {
                ObjectPrototype::Object(object)
            } else if let Some(proxy) = value.as_proxy() {
                ObjectPrototype::Proxy(proxy)
            } else {
                ObjectPrototype::Value(value)
            }
        }
    }
}

/// `prototype`'s root shape through the heap's one shape authority: the
/// `null`-prototype chain, the chain cached on an ordinary prototype, or a
/// fresh root for a non-ordinary prototype. Every new pair is registered
/// before publication, including heap-only callers.
pub(crate) fn heap_instance_root(
    prototype: ObjectPrototype,
    heap: &mut GcHeap,
    capacity: usize,
    state: ShapeState,
    external_visit: &mut PendingRoots<'_>,
) -> Result<ShapeHandle, otter_gc::OutOfMemory> {
    let prototype_value = match prototype {
        ObjectPrototype::Null => Value::null(),
        ObjectPrototype::Object(object) => Value::object(object),
        ObjectPrototype::Proxy(proxy) => Value::proxy(proxy),
        ObjectPrototype::Value(value) => value,
    };
    let ordinary_proto = prototype_value.as_object().unwrap_or_else(JsObject::null);
    let state = state.with_dictionary(false).with_lookup(
        LookupFact::NonOrdinaryPrototype,
        !prototype_value.is_null() && ordinary_proto.is_null(),
    );
    if state.is_provisional() {
        let prototype = if prototype_value.is_null() {
            shape_body::ShapePrototype::Null
        } else if !ordinary_proto.is_null() {
            shape_body::ShapePrototype::Object(ordinary_proto)
        } else {
            shape_body::ShapePrototype::Value(prototype_value)
        };
        return shape_interner::ShapeInterner::new_root(
            heap,
            prototype,
            capacity,
            ShapeHandle::null(),
            state,
            external_visit,
        );
    }
    if prototype_value.is_null() {
        let head = shape_body::null_root_head(heap);
        if let Some(root) = shape_body::root_for_layout(head, capacity, state) {
            return Ok(root);
        }
        let root = shape_interner::ShapeInterner::new_root(
            heap,
            shape_body::ShapePrototype::Null,
            capacity,
            head,
            state,
            external_visit,
        )?;
        shape_body::set_null_root(heap, root);
        return Ok(root);
    }
    if !ordinary_proto.is_null() {
        let previous = cached_instance_root(ordinary_proto, heap).unwrap_or_else(ShapeHandle::null);
        if let Some(root) = shape_body::root_for_layout(previous, capacity, state) {
            return Ok(root);
        }
        let scope = otter_gc::HandleScope::new(heap.handle_stack());
        let ordinary_proto = scope.local(ordinary_proto, heap);
        let root = shape_interner::ShapeInterner::new_root(
            heap,
            shape_body::ShapePrototype::Object(ordinary_proto.for_store(heap)),
            capacity,
            previous,
            state,
            external_visit,
        )?;
        let mut ordinary_proto = ordinary_proto.for_store(heap);
        cache_instance_root(&mut ordinary_proto, heap, root)?;
        return Ok(root);
    }
    shape_interner::ShapeInterner::new_root(
        heap,
        shape_body::ShapePrototype::Value(prototype_value),
        capacity,
        ShapeHandle::null(),
        state,
        external_visit,
    )
}

/// A shape prototype in the ordinary mutation owner's representation.
fn object_prototype_of_shape(prototype: shape_body::ShapePrototype) -> ObjectPrototype {
    match prototype {
        shape_body::ShapePrototype::Null => ObjectPrototype::Null,
        shape_body::ShapePrototype::Object(object) => ObjectPrototype::Object(object),
        shape_body::ShapePrototype::Value(value) => object_prototype_of_value(Some(value)),
    }
}

/// After this many out-of-object properties a new computed name starts a
/// dictionary. A key already used in a hidden class is evidence of a record
/// copy (for example, enumerating an options object). Keep those fields
/// shaped up to the same hard limit as a named store.
const KEYED_FAST_PROPERTIES: usize = 12;

/// Normalize only for an addition that would stop extending the shape.
pub(crate) fn normalize_before_keyed_addition(
    obj: &mut JsObject,
    heap: &mut GcHeap,
    atom: crate::property_atom::AtomId,
) -> Result<(), otter_gc::OutOfMemory> {
    if !keyed_addition_normalizes(*obj, heap, atom) {
        return Ok(());
    }
    normalize_to_dictionary(obj, heap)
}

/// A canonical shape-key string is created when a field is first used by a
/// hidden class. Looking it up neither interns a new name nor retains a shape.
pub(crate) fn keyed_addition_normalizes(
    obj: JsObject,
    heap: &GcHeap,
    atom: crate::property_atom::AtomId,
) -> bool {
    let shape = shape(obj, heap);
    let state = shape_body::state_of(shape);
    if state.is_dictionary() || !state.is_extensible() || state.is_prototype() || state.is_opaque()
    {
        return false;
    }
    let count = shape_body::property_count_of(shape);
    count >= MAX_FAST_PROPERTIES
        || (count as usize >= shape_body::inline_capacity_of(shape) + KEYED_FAST_PROPERTIES
            && crate::isolate_names::IsolateNames::of(heap)
                .key_string(atom)
                .is_none())
}

/// Move a keyed object's string-keyed properties into dictionary storage,
/// keeping their order, values and attributes. A dictionary object is left
/// as is.
fn normalize_to_dictionary(
    obj: &mut JsObject,
    heap: &mut GcHeap,
) -> Result<(), otter_gc::OutOfMemory> {
    materialize_slots(obj, heap)
}

fn prototype_same(a: &ObjectPrototype, b: &ObjectPrototype) -> bool {
    match (a, b) {
        (ObjectPrototype::Null, ObjectPrototype::Null) => true,
        (ObjectPrototype::Object(x), ObjectPrototype::Object(y)) => x == y,
        (ObjectPrototype::Proxy(x), ObjectPrototype::Proxy(y)) => x.ptr_eq(*y),
        (ObjectPrototype::Value(x), ObjectPrototype::Value(y)) => same_prototype_value(x, y),
        _ => false,
    }
}

fn same_prototype_value(a: &Value, b: &Value) -> bool {
    if let (Some(x), Some(y)) = (a.as_object(), b.as_object()) {
        return x == y;
    }
    if let (Some(x), Some(y)) = (a.as_array(), b.as_array()) {
        return crate::array::ptr_eq(x, y);
    }
    false
}

/// Remove an own property. Per ECMA-262 §10.1.10 OrdinaryDelete:
/// returns `true` when the property is absent or successfully
/// removed; returns `false` only when the property exists and is
/// non-configurable.
///
/// # Spec
///
/// - <https://tc39.es/ecma262/#sec-ordinarydelete>
pub fn delete(
    obj: &mut JsObject,
    heap: &mut GcHeap,
    key: &str,
) -> Result<bool, otter_gc::OutOfMemory> {
    let atom = crate::isolate_names::names(heap).lookup(key);
    let Some(slot) = heap.read_payload(*obj, |body| own_atom_slot(heap, body, atom)) else {
        return Ok(true);
    };
    if !slot.flags.configurable() {
        return Ok(false);
    }
    remove_resolved_slot(obj, heap, slot.offset, Some(key))?;
    Ok(true)
}

/// Remove exactly the resolved slot. A final shape transition unwinds to
/// its parent. Otherwise publish the compacted dictionary just once.
fn remove_resolved_slot(
    obj: &mut JsObject,
    heap: &mut GcHeap,
    offset: u32,
    name: Option<&str>,
) -> Result<(), otter_gc::OutOfMemory> {
    let source = shape(*obj, heap);
    if shape_body::is_dictionary_of(source) {
        let index = offset as usize;
        heap.edit_current(*obj, (index, name), |body, (index, name)| {
            body.enter_dictionary_mode(false);
            body.remove_slot(index);
            body.edit_exotic(|exotic| {
                crate::heap_read::edit_table(exotic, KEYS, |keys, units| keys.remove(units, index))
                    .expect("existing dictionary key");
            });
            remove_mapped_argument(body, name.expect("dictionary slots are string keys"));
        });
    } else if offset + 1 == shape_body::property_count_of(source) {
        let parent = shape_body::parent_of(source);
        assert!(
            !parent.is_null(),
            "a counted final property has a shape parent"
        );
        heap.store_with(
            *obj,
            parent,
            (offset, name),
            |body, parent, (offset, name)| {
                body.invalidate_prototype_proofs();
                body.write_word(offset as usize, Value::undefined());
                body.adopt_shared_shape(parent);
                if let Some(name) = name {
                    remove_mapped_argument(body, name);
                }
                body.debug_verify_field_layout();
            },
        );
    } else {
        materialize::convert(obj, heap, Some(offset as usize))?;
        if let Some(name) = name {
            heap.edit_current(*obj, name, remove_mapped_argument);
        }
    }
    Ok(())
}

/// Force-remove an own data property only while it still holds `expected`.
///
/// Runtime publication transactions use this after an abrupt completion. The
/// identity guard prevents rollback from deleting a replacement installed by
/// re-entrant JavaScript. When the guarded slot is still present, removal
/// deliberately bypasses `configurable`: JavaScript may have tightened the
/// descriptor after publication, but that must not pin a failed transaction in
/// an internal cache.
///
/// Accessor properties never match, so rollback does not invoke user code.
pub(crate) fn delete_if_same_data(
    obj: &mut JsObject,
    heap: &mut otter_gc::GcHeap,
    key: &str,
    expected: Value,
) -> Result<bool, otter_gc::OutOfMemory> {
    let atom = crate::isolate_names::names(heap).lookup(key);
    let Some(slot) = heap.read_payload(*obj, |body| own_atom_slot(heap, body, atom)) else {
        return Ok(false);
    };
    if slot.is_accessor
        || !heap.read_payload(*obj, |body| {
            crate::abstract_ops::is_strictly_equal(
                &body.data_value(heap, slot.offset as usize),
                &expected,
                heap,
            )
        })
    {
        return Ok(false);
    }
    remove_resolved_slot(obj, heap, slot.offset, Some(key))?;
    Ok(true)
}

/// Set or overwrite a symbol-keyed own data property through the
/// same descriptor-aware `[[Set]]` data-write core as string keys.
///
/// Fires the GC write barrier when `value` carries a `Gc<…>`
/// handle.
pub fn ordinary_set_symbol_data_property(
    obj: &mut JsObject,
    heap: &mut GcHeap,
    key: JsSymbol,
    value: Value,
) -> Result<bool, otter_gc::OutOfMemory> {
    ordinary_set::symbol(obj, heap, key, value)
}

/// Remove a symbol-keyed own property.
pub fn delete_symbol(
    obj: &mut JsObject,
    heap: &mut otter_gc::GcHeap,
    key: JsSymbol,
) -> Result<bool, otter_gc::OutOfMemory> {
    if let Some(slot) = key
        .minted_atom(heap)
        .and_then(|atom| heap.read_payload(*obj, |body| own_atom_slot(heap, body, atom)))
    {
        if !slot.flags.configurable() {
            return Ok(false);
        }
        remove_resolved_slot(obj, heap, slot.offset, None)?;
        return Ok(true);
    }
    delete_materialized_symbol(*obj, heap, key)
}

fn delete_materialized_symbol(
    obj: JsObject,
    heap: &mut GcHeap,
    key: JsSymbol,
) -> Result<bool, otter_gc::OutOfMemory> {
    let Some(table) = heap.read_payload(obj, |body| body.symbol_table(heap)) else {
        return Ok(true);
    };
    let found = symbol_table::read(heap, table, |entries| {
        entries
            .find(key.handle())
            .map(|(index, slot)| (index, slot.flags.configurable()))
    });
    let Some((pos, configurable)) = found else {
        return Ok(true);
    };
    if configurable {
        heap.edit_current(obj, (), |body, ()| body.invalidate_prototype_proofs());
        symbol_table::remove(heap, table, pos);
    }
    Ok(configurable)
}

// ---------- descriptor surface --------------------------------------------

/// `Object.defineProperty` core — performs §10.1.6
/// OrdinaryDefineOwnProperty, returning `true` on success and
/// `false` when the request is rejected (non-configurable
/// re-definition, etc.).
///
/// # Algorithm
/// Per ECMA-262 §10.1.6.3 ValidateAndApplyPropertyDescriptor:
/// 1. If the property is absent and the object is non-extensible
///    return `false`.
/// 2. If absent and extensible, install the descriptor (filling
///    in default attribute bits with `false`).
/// 3. If present, validate against the existing descriptor:
///    - Same descriptor → no-op success.
///    - Existing non-configurable rejects: configurable→true,
///      enumerable change, kind change, or (data) writable→true
///      / value change while non-writable.
///    - Otherwise overwrite the slot with the merged result of
///      the supplied + existing descriptors.
///
/// Fires the GC write barrier on every stored `Value` carrying a
/// `Gc<…>` handle.
///
/// # See also
/// - <https://tc39.es/ecma262/#sec-ordinarydefineownproperty>
/// - <https://tc39.es/ecma262/#sec-validateandapplypropertydescriptor>
///
/// Field-presence-aware §10.1.6.3 OrdinaryDefineOwnProperty for
/// string-keyed properties. A `PropertyDescriptor`-based
/// `[[DefineOwnProperty]]`: missing fields preserve the existing value,
/// missing-and-new defaults to spec defaults (§10.1.6.3 step 5).
pub fn define_own_property_partial(
    obj_ref: &mut JsObject,
    heap: &mut otter_gc::GcHeap,
    key: &str,
    descriptor: PartialPropertyDescriptor,
) -> Result<bool, otter_gc::OutOfMemory> {
    descriptor_install::define_string(obj_ref, heap, key, descriptor)
}

/// Field-presence-aware §10.1.6.3 for symbol-keyed properties.
/// Allocation failures preserve their typed cause; `false` means rejection.
pub fn define_own_symbol_property_partial(
    obj_ref: &mut JsObject,
    heap: &mut otter_gc::GcHeap,
    key: JsSymbol,
    descriptor: PartialPropertyDescriptor,
) -> Result<bool, otter_gc::OutOfMemory> {
    descriptor_install::define_symbol(obj_ref, heap, key, descriptor, true)
}

/// §10.1.6.3 for a fully specified string-keyed descriptor.
/// Both full and partial forms use the same field-presence validation owner.
pub fn define_own_property(
    obj: JsObject,
    heap: &mut otter_gc::GcHeap,
    key: &str,
    descriptor: PropertyDescriptor,
) -> Result<bool, otter_gc::OutOfMemory> {
    define_own_property_in_place(&mut { obj }, heap, key, descriptor)
}

/// Define a full descriptor and update the caller's moving receiver slot.
/// Allocation failures preserve their typed cause; `false` means rejection.
pub fn define_own_property_in_place(
    obj_ref: &mut JsObject,
    heap: &mut otter_gc::GcHeap,
    key: &str,
    descriptor: PropertyDescriptor,
) -> Result<bool, otter_gc::OutOfMemory> {
    define_own_property_partial(
        obj_ref,
        heap,
        key,
        PartialPropertyDescriptor::from_full(&descriptor),
    )
}

/// Define a full symbol descriptor through the same partial validation owner.
pub fn define_own_symbol_property(
    obj: JsObject,
    heap: &mut otter_gc::GcHeap,
    key: JsSymbol,
    descriptor: PropertyDescriptor,
) -> Result<bool, otter_gc::OutOfMemory> {
    define_own_symbol_property_partial(
        &mut { obj },
        heap,
        key,
        PartialPropertyDescriptor::from_full(&descriptor),
    )
}

impl otter_gc::GcStore for PropertyDescriptor {
    fn visit_gc_edges(&self, visitor: &mut (impl FnMut(otter_gc::GcEdge) + ?Sized)) {
        match &self.kind {
            DescriptorKind::Data { value } => value.visit_gc_edges(visitor),
            DescriptorKind::Accessor { getter, setter } => {
                if let Some(getter) = getter {
                    getter.visit_gc_edges(visitor);
                }
                if let Some(setter) = setter {
                    setter.visit_gc_edges(visitor);
                }
            }
        }
    }
}

/// Resolve a store whose starting object also receives the write.
pub(crate) fn resolve_set_atomized(
    obj: JsObject,
    heap: &GcHeap,
    key: AtomizedPropertyKey<'_>,
) -> SetOutcome {
    resolve_assignment(obj, heap, key, true).0
}

/// Resolve an ordinary assignment with `obj` as both target and receiver.
pub fn resolve_set(obj: JsObject, heap: &GcHeap, key: &str) -> SetOutcome {
    let id = crate::isolate_names::names(heap).lookup(key);
    resolve_set_atomized(
        obj,
        heap,
        AtomizedPropertyKey::new(crate::property_atom::PropertyAtom::new(id), key),
    )
}

/// `Object.preventExtensions(o)` core — clears the
/// `[[Extensible]]` slot. Always succeeds for ordinary objects.
///
/// # See also
/// - <https://tc39.es/ecma262/#sec-ordinarypreventextensions>
pub fn prevent_extensions(
    obj: &mut JsObject,
    heap: &mut GcHeap,
) -> Result<(), otter_gc::OutOfMemory> {
    let target = state(*obj, heap).with_extensible(false);
    state_transition::transition_state(obj, heap, target)
}

/// `Object.seal(o)` core — clears `[[Extensible]]` and toggles
/// `[[Configurable]]` to `false` on every own property.
///
/// # See also
/// - <https://tc39.es/ecma262/#sec-setintegritylevel>
pub fn seal(obj: &mut JsObject, heap: &mut GcHeap) -> Result<(), otter_gc::OutOfMemory> {
    integrity_transition::apply(obj, heap, descriptor_mutation::IntegrityLevel::Sealed)
}

/// `Object.seal` for a shaped object, transitioning to `new_shape` — the
/// attribute-encoding hidden class that records every slot as non-configurable
/// and carries non-extensible state. Shape descriptors are the only ordinary
/// attribute authority; symbol-keyed slots mutate through the retirement owner.
pub(crate) fn seal_with_shape(obj: JsObject, heap: &mut otter_gc::GcHeap, new_shape: ShapeHandle) {
    install_integrity_shape(
        obj,
        heap,
        new_shape,
        descriptor_mutation::IntegrityLevel::Sealed,
    );
}

impl crate::heap_read::RootData for descriptor_mutation::IntegrityLevel {}

fn install_integrity_shape(
    obj: JsObject,
    heap: &mut GcHeap,
    new_shape: ShapeHandle,
    level: descriptor_mutation::IntegrityLevel,
) {
    descriptor_mutation::apply_integrity_level(obj, heap, level);
    debug_assert_object_shape_handle(new_shape, "shape-slot store");
    assert!(
        !shape_body::state_of(new_shape).is_extensible(),
        "integrity shape is non-extensible"
    );
    state_transition::install_state_shape(obj, heap, new_shape);
}

/// `Object.freeze(o)` core — clears `[[Extensible]]`, then for
/// every own property: data slots become non-writable and
/// non-configurable; accessor slots become non-configurable.
///
/// # See also
/// - <https://tc39.es/ecma262/#sec-setintegritylevel>
pub fn freeze(obj: &mut JsObject, heap: &mut GcHeap) -> Result<(), otter_gc::OutOfMemory> {
    integrity_transition::apply(obj, heap, descriptor_mutation::IntegrityLevel::Frozen)
}

/// `Object.freeze` for a shaped object, transitioning to `new_shape` — the
/// attribute-encoding hidden class that records data slots as
/// non-writable/non-configurable and accessor slots as non-configurable, with
/// immutable non-extensible state. Symbols use the common retirement owner.
pub(crate) fn freeze_with_shape(
    obj: JsObject,
    heap: &mut otter_gc::GcHeap,
    new_shape: ShapeHandle,
) {
    install_integrity_shape(
        obj,
        heap,
        new_shape,
        descriptor_mutation::IntegrityLevel::Frozen,
    );
}

// ---------- iteration view -----------------------------------------------

/// Read-only snapshot of an object's properties in insertion
/// order. Used by debug rendering, JSON serialisation, and
/// `Object.keys`.
///
/// Built by [`with_properties`] under a `read_payload` borrow so
/// callers can iterate without copying the slot vector. The view
/// borrows from a transient `&ObjectBody` reference; it cannot
/// outlive the closure scope.
pub struct Properties<'a> {
    body: &'a ObjectBody,
    /// Heap used to resolve shape and accessor metadata during iteration.
    heap: &'a otter_gc::GcHeap,
    /// `(key, flat slot index, flags, is_accessor)` in ordinary own-key order.
    /// Per-slot attributes are captured at build time (where the hidden class
    /// is reachable through the heap) so iteration needs no further shape walk
    /// and the common shaped object carries no per-slot metadata.
    string_keys: Vec<(&'a str, usize, PropertyFlags, bool)>,
}

impl<'a> Properties<'a> {
    /// Iterate every `(key, data-value)` pair in ordinary own-key
    /// order, regardless of enumerability. Accessor slots are
    /// surfaced as the sentinel `Value::Undefined` — callers that
    /// need accessor fidelity must consult [`get_own_descriptor`]
    /// directly.
    pub fn iter(&self) -> impl Iterator<Item = (&str, Value)> {
        self.string_keys.iter().map(|(key, idx, _, is_accessor)| {
            let value = if !*is_accessor {
                self.body.data_value(self.heap, *idx)
            } else {
                Value::undefined()
            };
            (*key, value)
        })
    }

    /// Iterate string keys in ordinary own-key order.
    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.string_keys.iter().map(|(key, _, _, _)| *key)
    }

    /// Iterate symbol-keyed own properties in insertion order.
    /// Used by `Object.getOwnPropertySymbols` (§20.1.2.13) and
    /// `Reflect.ownKeys` (§28.1.16) to surface symbol keys.
    pub fn symbol_keys(&self) -> impl Iterator<Item = JsSymbol> + '_ {
        symbol_slots::own_symbol_entries(self.heap, self.body)
            .into_iter()
            .map(|(k, _)| k)
    }

    /// Iterate `(key, data-value)` pairs in ordinary own-key order,
    /// skipping accessor and non-enumerable slots. Used by
    /// JSON.stringify and `for…in` once it lands.
    pub fn enumerable_data_iter(&self) -> impl Iterator<Item = (&str, Value)> {
        self.string_keys
            .iter()
            .filter_map(|(key, idx, flags, is_accessor)| {
                if !flags.enumerable() {
                    return None;
                }
                if !*is_accessor {
                    Some((*key, self.body.data_value(self.heap, *idx)))
                } else {
                    None
                }
            })
    }

    /// `(key, flat slot index)` for every enumerable own **string-keyed
    /// data** property, in ordinary own-key order — or `None` if any
    /// enumerable own string property is an accessor.
    ///
    /// JSON.stringify's fast object path uses this to read each value
    /// directly by slot offset (re-validated against the live shape per
    /// key) instead of re-resolving the key through `[[Get]]`. `None`
    /// forces the observable `[[Get]]` path, since an enumerable getter
    /// has side effects the fast path must not skip.
    pub fn enumerable_string_data_offsets(&self) -> Option<Vec<(String, u16)>> {
        let mut out = Vec::with_capacity(self.string_keys.len());
        for (key, idx, flags, is_accessor) in &self.string_keys {
            if !flags.enumerable() {
                continue;
            }
            if *is_accessor {
                return None;
            }
            out.push(((*key).to_owned(), u16::try_from(*idx).ok()?));
        }
        Some(out)
    }

    /// Iterate enumerable own-key names (string-keyed only) in
    /// ordinary own-key order.
    pub fn enumerable_keys(&self) -> impl Iterator<Item = &str> {
        self.string_keys
            .iter()
            .filter_map(|(key, _, flags, _)| flags.enumerable().then_some(*key))
    }

    /// Iterate `(symbol, data-value)` pairs over enumerable
    /// symbol-keyed own data properties in insertion order. Used by
    /// `Object.assign` (§20.1.2.1 step 4.c.ii) which copies every
    /// enumerable own string *and* symbol key from the source.
    pub fn enumerable_symbol_data_iter(&self) -> impl Iterator<Item = (JsSymbol, Value)> + '_ {
        symbol_slots::own_symbol_entries(self.heap, self.body)
            .into_iter()
            .filter_map(|(sym, slot)| {
                if !slot.flags.enumerable() {
                    return None;
                }
                if slot.kind.is_data() {
                    Some((sym, slot.value))
                } else {
                    None
                }
            })
    }
}

fn ordinary_string_key_entries<'a>(heap: &'a GcHeap, body: &ObjectBody) -> Vec<(&'a str, usize)> {
    let names = crate::isolate_names::names(heap);
    let spelling = |atom| {
        names
            .spelling(atom)
            .expect("a string atom has its spelling")
            .as_ref()
    };
    let mut entries = Vec::with_capacity(body_property_count(heap, body));
    if body.is_dictionary() {
        body.with_dict_keys(|table| {
            for slot in 0..table.len() {
                entries.push((spelling(table.atom_at(slot)), slot));
            }
        });
    } else {
        shape_body::visit_string_atoms(heap, body.shape, |atom, slot| {
            entries.push((spelling(atom), slot as usize));
        });
    }
    order_string_key_entries(entries)
}

/// The key a replayed hidden-class slot is added under.
#[derive(Debug, Clone)]
pub(crate) enum SlotName {
    /// A string key, by its spelling.
    Str(String),
    /// A symbol key.
    Symbol(JsSymbol),
}

impl SlotName {
    /// Whether this key is a Private Name, which no integrity level touches.
    #[must_use]
    pub(crate) fn is_private_name(&self) -> bool {
        matches!(self, Self::Symbol(key) if key.is_private_name())
    }
}

/// Whether a dictionary-mode body's storage can be described by a hidden
/// class: no lookup fact but a non-ordinary [[Prototype]] (a function value,
/// which leaves own named storage ordinary), and a slot per key, at most the
/// named-property limit — a prototype collects its class's methods, so the
/// keyed-addition limit does not apply.
fn dictionary_describable(body: &ObjectBody) -> bool {
    let facts = ShapeState::OPAQUE_LOOKUP_MASK & !ShapeState::OPAQUE_PROTOTYPE_MASK;
    let count = body.dict_key_count();
    body.is_dictionary()
        && body.state().bits() & facts == 0
        && count <= MAX_NAMED_FAST_PROPERTIES as usize
        && body.meta_geometry().map_or(0, |(len, _)| len) == count
}

/// Ordered `(key, flags, is_accessor)` for every own string-keyed slot of a
/// dictionary-mode object, in slot order, when its storage can be described by
/// a hidden class instead.
///
/// `None` when the object already has one, when it left fast-shape mode (a
/// delete makes the append-only key history a lie), or when it holds more slots
/// than fast storage keeps. The caller replays the returned slots from the
/// empty root to obtain the class, then installs it with [`adopt_fast_shape`].
#[must_use]
pub(crate) fn dictionary_ordered_slot_attrs(
    obj: JsObject,
    heap: &otter_gc::GcHeap,
) -> Option<Vec<(SlotName, PropertyFlags, bool)>> {
    heap.read_payload(obj, |body| {
        if !dictionary_describable(body) {
            return None;
        }
        let names = crate::isolate_names::names(heap);
        Some(
            body.with_dict_keys(|keys| {
                body.with_slots(|slots| {
                    slots
                        .iter()
                        .enumerate()
                        .map(|(offset, meta)| {
                            let key = names
                                .spelling(keys.atom_at(offset))
                                .expect("dictionary key spelling")
                                .to_string();
                            (SlotName::Str(key), meta.flags, meta.is_accessor)
                        })
                        .collect()
                })
                .unwrap_or_default()
            })
            .unwrap_or_default(),
        )
    })
}

/// Re-point a dictionary-mode object at `shape`, which must record exactly its
/// current slots, in order, with their current attributes.
///
/// The object leaves dictionary storage entirely: the key vector, the key index
/// and the materialized per-slot metadata are dropped and the hidden class
/// becomes the sole source of slot offsets and attributes. That is what lets an
/// inline cache name the receiver — a guard identifies a receiver by its shape,
/// and a dictionary object has none.
pub(crate) fn adopt_fast_shape(obj: JsObject, heap: &mut otter_gc::GcHeap, shape: ShapeHandle) {
    debug_assert_object_shape_handle(shape, "slow-to-fast migration");
    debug_assert_eq!(
        heap.read_payload(obj, |body| body.dict_key_count()),
        shape_body::shape_property_count(heap, shape) as usize,
        "migrated hidden class must record every dictionary slot"
    );
    let retained = heap.store_with(obj, shape, (), |body, shape, ()| {
        body.invalidate_prototype_proofs();
        assert_eq!(
            body.inline_capacity(),
            shape_body::inline_capacity_of(shape),
            "shape transition changed object footprint"
        );
        let retained = body.adopt_lineage(shape);
        body.try_edit_exotic(|exotic| {
            exotic.dictionary_shape_id = ShapeId::UNASSIGNED;
            crate::heap_read::edit_table(exotic, KEYS, DictKeysBody::clear);
            crate::heap_read::edit_table(exotic, METAS, |table, _| table.clear());
        });
        retained
    });
    retained.observe(heap, obj);
}

#[must_use]
pub(crate) fn shape_ordered_slot_attrs(
    heap: &otter_gc::GcHeap,
    shape: ShapeHandle,
) -> Vec<(SlotName, PropertyFlags, bool)> {
    shape_body::shape_keys_ordered(heap, shape)
        .into_iter()
        .map(|(key, slot)| {
            let name = match key.as_string() {
                Some(key) => SlotName::Str(JsString::from_handle(key, heap).to_key_spelling(heap)),
                None => SlotName::Symbol(JsSymbol::from_handle(
                    heap,
                    key.as_symbol()
                        .expect("a shape key is a string or a symbol"),
                )),
            };
            (name, slot.flags, slot.is_accessor)
        })
        .collect()
}

/// Convert all own properties without a pending write.
fn materialize_slots(obj: &mut JsObject, heap: &mut GcHeap) -> Result<(), otter_gc::OutOfMemory> {
    materialize::convert(obj, heap, None)
}

fn order_string_key_entries(entries: Vec<(&str, usize)>) -> Vec<(&str, usize)> {
    let mut integer_indices = Vec::new();
    let mut string_keys = Vec::new();

    for (key, slot) in entries {
        if let Some(array_index) = key_order::array_index_property_name(key) {
            integer_indices.push((array_index, key, slot));
        } else {
            string_keys.push((key, slot));
        }
    }

    integer_indices.sort_by_key(|(array_index, _, _)| *array_index);

    let mut ordered = Vec::with_capacity(integer_indices.len() + string_keys.len());
    ordered.extend(
        integer_indices
            .into_iter()
            .map(|(_, key, slot)| (key, slot)),
    );
    ordered.extend(string_keys);
    ordered
}

/// The string keys of a shaped object as the hidden class's own key
/// strings, in ordinary own-key order: array indices ascending, then every
/// other key in insertion order. Nothing is allocated on the heap, so the
/// values need no rooting while the caller collects them. `None` for a
/// dictionary-mode object, whose keys are not string cells.
pub(crate) fn shaped_string_key_values(obj: JsObject, heap: &GcHeap) -> Option<Vec<Value>> {
    heap.read_payload(obj, |body| {
        if body.is_dictionary() {
            return None;
        }
        Some(shape_body::shape_string_key_values::<false>(
            heap, body.shape,
        ))
    })
}

/// The symbol keys of `obj`'s own properties, Private Names excluded, in
/// insertion order.
pub(crate) fn own_symbol_key_values(obj: JsObject, heap: &GcHeap) -> Vec<Value> {
    heap.read_payload(obj, |body| {
        symbol_slots::own_symbol_entries(heap, body)
            .into_iter()
            .map(|(key, _)| key)
            .filter(|key| !key.is_private_name())
            .map(Value::symbol)
            .collect()
    })
}

/// Run `f` with a [`Properties`] snapshot of `obj`'s string-keyed
/// and symbol-keyed own properties. The view does not escape the
/// closure scope.
pub fn with_properties<R>(
    obj: JsObject,
    heap: &otter_gc::GcHeap,
    f: impl FnOnce(Properties<'_>) -> R,
) -> R {
    heap.read_payload(obj, |body| {
        let string_keys = ordinary_string_key_entries(heap, body)
            .into_iter()
            .map(|(key, idx)| {
                let (flags, is_accessor) = body.slot_attrs(heap, idx);
                (key, idx, flags, is_accessor)
            })
            .collect();
        f(Properties {
            body,
            heap,
            string_keys,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use otter_gc::GcHeap;

    fn fresh_heap() -> GcHeap {
        GcHeap::new().expect("init heap")
    }

    fn total_allocations(heap: &mut GcHeap) -> u64 {
        heap.gc_stats()
            .by_type
            .iter()
            .map(|row| row.alloc_count_total)
            .sum()
    }

    #[test]
    fn exotic_image_retains_wrapper_edges_and_scalar_presence_after_moving_gc() {
        let mut source = crate::Interpreter::new().unwrap();
        let object = source.alloc_bare_object().unwrap();
        source.set_global("wrapper", Value::object(object)).unwrap();
        let current = |vm: &crate::Interpreter| {
            get(vm.global_this(), vm.gc_heap(), "wrapper")
                .unwrap()
                .as_object()
                .unwrap()
        };
        let mut object = current(&source);
        set_boolean_data(&mut object, source.gc_heap_mut(), false).unwrap();
        set_error_data(&mut object, source.gc_heap_mut()).unwrap();
        set_is_raw_json(&mut object, source.gc_heap_mut(), true).unwrap();
        assert!(is_raw_json(object, source.gc_heap()));
        set_is_raw_json(&mut object, source.gc_heap_mut(), false).unwrap();
        set_number_data(&mut object, source.gc_heap_mut(), NumberValue::Double(-0.0)).unwrap();
        set_date_data(&mut object, source.gc_heap_mut(), f64::NAN);
        let symbol = source.symbol_for_key("wrapper-symbol").unwrap();
        set_symbol_data(&mut current(&source), source.gc_heap_mut(), symbol).unwrap();
        let integer = BigIntValue::from_i32(source.gc_heap_mut(), -17).unwrap();
        set_bigint_data(&mut current(&source), source.gc_heap_mut(), integer).unwrap();
        let rendered = JsString::from_str("rendered", source.gc_heap_mut()).unwrap();
        set_error_stack_string(current(&source), source.gc_heap_mut(), rendered);
        source.collect_minor_tracing_runtime_roots();
        source.force_gc().unwrap();
        let image = source.capture_isolate_snapshot().unwrap();
        let mut restored = crate::Interpreter::from_isolate_snapshot(
            &image,
            &otter_resource::ResourceAccount::default(),
        )
        .unwrap();
        let symbol = restored.symbol_for_key("wrapper-symbol").unwrap();
        let object = current(&restored);
        let heap = restored.gc_heap();
        assert_eq!(boolean_data(object, heap), Some(false));
        assert!(has_error_data(object, heap));
        assert!(!is_raw_json(object, heap));
        assert_eq!(
            number_data(object, heap).unwrap().as_f64().to_bits(),
            (-0.0_f64).to_bits()
        );
        assert!(date_data(object, heap).unwrap().is_nan());
        assert_eq!(symbol_data(object, heap).unwrap().handle(), symbol.handle());
        assert_eq!(
            bigint_data(object, heap).unwrap().to_i64_wrapping(heap),
            -17
        );
        assert_eq!(
            error_stack_string(object, heap)
                .unwrap()
                .to_lossy_string(heap),
            "rendered"
        );
    }

    #[test]
    fn old_host_sidecar_alone_keeps_a_young_slot_alive() {
        struct Payload(HostValueSlot);
        impl TracedHostObjectData for Payload {
            fn trace_gc_slots(&mut self, tracer: &mut HostDataTracer<'_>) {
                tracer.trace(&mut self.0);
            }
            fn visit_function_ids(&self, tracer: &mut HostCodeLivenessTracer<'_>) {
                tracer.trace(&self.0);
            }
        }

        impl HostObjectData for Payload {}

        let mut heap = fixture_heap();
        heap.set_gc_stress(0, false);
        // The same Rust type may be installed untraced. Such an owner
        // must refuse writes even when the requested payload type matches.
        let plain =
            alloc_host_object_with_roots(&mut heap, Payload(HostValueSlot::empty()), &mut |_| {})
                .unwrap();
        assert!(matches!(
            store_host_value(
                plain,
                &mut heap,
                Value::undefined(),
                |_: &mut Payload| panic!("untraced owner")
            ),
            Err(HostObjectError::TypeMismatch { .. })
        ));
        let scope = otter_gc::HandleScope::new(heap.handle_stack());
        let shape = fixture_root_shape(&mut heap).unwrap();
        let host = scope.local(
            alloc_traced_host_object_with_shape_roots(
                &mut heap,
                shape,
                Payload(HostValueSlot::empty()),
                &mut |_| {},
            )
            .unwrap(),
            &heap,
        );
        for _ in 0..2 {
            heap.collect_minor(otter_gc::EmptyRoots).unwrap();
        }
        let child = alloc_fixture_object_with_roots(&mut heap, &mut |_| {}).unwrap();
        let object = Value::from_local(&heap, &host).as_object().unwrap();
        let sidecar = host.read(&heap, |body| body.exotic.get());
        assert!(!heap.in_young_region(sidecar.raw()));
        assert!(heap.in_young_region(child.raw()));
        store_host_value(
            object,
            &mut heap,
            Value::object(child),
            |data: &mut Payload| &mut data.0,
        )
        .unwrap();
        heap.collect_minor(otter_gc::EmptyRoots).unwrap();
        let object = Value::from_local(&heap, &host).as_object().unwrap();
        let moved = with_host_data(object, &heap, |data: &Payload| {
            data.0.value().as_object().unwrap()
        })
        .unwrap();
        assert_ne!(moved, child);
        assert_eq!(heap.debug_header_tag(moved), Some(OBJECT_BODY_TYPE_TAG));
    }

    #[test]
    fn native_constructor_keeps_one_traced_target_across_replacement() {
        let mut vm = crate::Interpreter::new().unwrap();
        vm.with_handle_scope(|vm, scope| {
            let object = vm.alloc_bare_object().unwrap();
            let owner = vm.scoped_value(scope, Value::object(object));
            for phase in 0..3 {
                let native = crate::NativeFunction::new(
                    vm.gc_heap_mut(),
                    "replacement",
                    |_ctx, _args, _captures| Ok(Value::UNDEFINED),
                )
                .unwrap();
                let current = vm.scoped_value(scope, Value::native_function(native));
                let mut object = vm.escape_scoped(owner).as_object().unwrap();
                if phase == 1 {
                    set_constructor_native(&mut object, vm.gc_heap_mut(), native).unwrap();
                } else {
                    set_call_native(&mut object, vm.gc_heap_mut(), native);
                }
                vm.collect_minor_tracing_runtime_roots();
                let object = vm.escape_scoped(owner).as_object().unwrap();
                let expected = vm.escape_scoped(current);
                assert_eq!(
                    call_native(object, vm.gc_heap()).map(Value::native_function),
                    Some(expected)
                );
                assert_eq!(
                    constructor_native(object, vm.gc_heap()).map(Value::native_function),
                    (phase != 0).then_some(expected)
                );
            }
        });
    }

    #[test]
    fn jit_semantic_guard_layout_is_frozen() {
        assert_eq!(std::mem::size_of::<ShapeState>(), 1);
        assert_eq!(OBJECT_BODY_EXOTIC_HANDLE_OFFSET, 8);
        assert_eq!(std::mem::size_of::<ExoticHandle>(), 4);
        assert!(std::mem::size_of::<ExoticSlots>() <= 104);
        let bits = [
            ShapeState::DICTIONARY_MASK,
            ShapeState::EXTENSIBLE_MASK,
            ShapeState::PROTOTYPE_MASK,
            ShapeState::STRING_WRAPPER_MASK,
            ShapeState::MAPPED_ARGUMENTS_MASK,
            ShapeState::HOST_LOOKUP_MASK,
            ShapeState::OPAQUE_PROTOTYPE_MASK,
            ShapeState::PROVISIONAL_MASK,
        ];
        assert_eq!(bits.iter().fold(0u8, |all, bit| all | bit), u8::MAX);
        assert_eq!(object_cell_bytes(2), 40);
    }

    #[test]
    fn empty_object_starts_with_zero_props() {
        let mut heap = fresh_heap();
        let o = alloc_object_old_for_fixture(&mut heap).unwrap();
        assert!(is_empty(o, &heap));
        assert_eq!(len(o, &heap), 0);
        assert_eq!(shape(o, &heap), shape_body::null_root(&heap));
    }

    #[test]
    fn runtime_object_allocation_installs_shape_root() {
        let mut interp = crate::Interpreter::new().expect("fixture interpreter bootstrap");
        let o = interp.alloc_bare_object().expect("object");

        assert_eq!(shape(o, interp.gc_heap()), interp.null_prototype_root());
    }

    #[test]
    fn runtime_data_assignment_advances_shape() {
        let mut interp = crate::Interpreter::new().expect("fixture interpreter bootstrap");
        interp.with_handle_scope(|interp, scope| {
            let receiver = interp.scoped_object_bare(scope).expect("object");
            let o = interp
                .escape_scoped(receiver)
                .as_object()
                .expect("object receiver");

            assert!(
                interp
                    .ordinary_set_data_property(o, "x", Value::boolean(true))
                    .expect("set")
            );

            // Assignment takes a value copy; the handle remains the current
            // receiver authority after a collecting hidden-class transition.
            let o = interp
                .escape_scoped(receiver)
                .as_object()
                .expect("current object receiver");
            let shape_handle = shape(o, interp.gc_heap());
            assert_eq!(interp.shape_offset_of(shape_handle, "x"), Some(0));
            assert_eq!(
                interp
                    .gc_heap()
                    .read_payload(o, |body| body.dict_key_count()),
                0
            );
        });
    }

    #[test]
    fn runtime_construction_set_advances_shape() {
        let mut interp = crate::Interpreter::new().expect("fixture interpreter bootstrap");
        let mut o = interp.alloc_bare_object().expect("object");

        interp
            .create_data_property(&mut o, "value", Value::number_i32(1))
            .expect("set value");
        interp
            .create_data_property(&mut o, "done", Value::boolean(false))
            .expect("set done");

        let shape_handle = shape(o, interp.gc_heap());
        assert_eq!(interp.shape_offset_of(shape_handle, "value"), Some(0));
        assert_eq!(interp.shape_offset_of(shape_handle, "done"), Some(1));
        assert_eq!(
            interp
                .gc_heap()
                .read_payload(o, |body| body.dict_key_count()),
            0
        );
    }

    #[test]
    fn runtime_construction_set_preserves_slots_when_fast_shape_overflows() {
        let mut interp = crate::Interpreter::new().expect("fixture interpreter bootstrap");
        let mut o = interp.alloc_bare_object().expect("object");

        for i in 0..MAX_FAST_PROPERTIES {
            let key = format!("p{i}");
            interp
                .create_data_property(&mut o, &key, Value::number_i32(i as i32))
                .expect("set fast property");
        }
        assert!(!is_dictionary(o, interp.gc_heap()));

        assert!(
            define_own_property_in_place(
                &mut o,
                interp.gc_heap_mut(),
                "overflow",
                PropertyDescriptor::data(Value::boolean(true), true, true, true)
            )
            .expect("fixture property allocation")
        );

        assert!(is_dictionary(o, interp.gc_heap()));
        assert_eq!(
            get_own(o, interp.gc_heap(), "p0"),
            Some(Value::number_i32(0))
        );
        assert_eq!(
            get_own(o, interp.gc_heap(), "p127"),
            Some(Value::number_i32(127))
        );
        assert_eq!(
            get_own(o, interp.gc_heap(), "overflow"),
            Some(Value::boolean(true))
        );
        let keys: Vec<String> = with_properties(o, interp.gc_heap(), |p| {
            p.keys().map(str::to_string).collect()
        });
        assert_eq!(keys.len(), MAX_FAST_PROPERTIES as usize + 1);
        assert_eq!(keys.first().map(String::as_str), Some("p0"));
        assert_eq!(keys.last().map(String::as_str), Some("overflow"));
    }

    #[test]
    fn keyed_additions_past_the_soft_limit_normalize_only_ordinary_objects() {
        let mut interp = crate::Interpreter::new().expect("fixture interpreter bootstrap");
        let mut other = interp.alloc_bare_object().expect("source record");
        interp
            .create_data_property(&mut other, "sharedField", Value::boolean(true))
            .expect("source field");
        let mut o = interp.alloc_bare_object().expect("object");
        let limit =
            shape_body::inline_capacity_of(shape(o, interp.gc_heap())) + KEYED_FAST_PROPERTIES;
        for i in 0..limit {
            interp
                .create_data_property(&mut o, &format!("k{i}"), Value::number_i32(i as i32))
                .expect("fast property");
            if i + 1 < limit {
                normalize_before_keyed_addition(
                    &mut o,
                    interp.gc_heap_mut(),
                    crate::property_atom::AtomId::NONE,
                )
                .expect("check");
                assert!(
                    !is_dictionary(o, interp.gc_heap()),
                    "below the limit at {i}"
                );
            }
        }
        // Another record declaring this field makes it a candidate for
        // shaped copies even after the keyed soft limit.
        assert_eq!(get_own(o, interp.gc_heap(), "sharedField"), None);
        let known = crate::isolate_names::names(interp.gc_heap()).lookup("sharedField");
        assert!(!keyed_addition_normalizes(o, interp.gc_heap(), known));
        normalize_before_keyed_addition(
            &mut o,
            interp.gc_heap_mut(),
            crate::property_atom::AtomId::NONE,
        )
        .expect("normalize");
        assert!(is_dictionary(o, interp.gc_heap()));
        assert_eq!(
            get_own(o, interp.gc_heap(), "k0"),
            Some(Value::number_i32(0))
        );
        let keys: Vec<String> = with_properties(o, interp.gc_heap(), |p| {
            p.keys().map(str::to_string).collect()
        });
        assert_eq!(keys.len(), limit);
        assert_eq!(
            keys.last().map(String::as_str),
            Some(format!("k{}", limit - 1).as_str())
        );

        let mut prototype = interp
            .realm_intrinsics()
            .object_prototype()
            .expect("realm Object.prototype");
        let was_dictionary = is_dictionary(prototype, interp.gc_heap());
        normalize_before_keyed_addition(
            &mut prototype,
            interp.gc_heap_mut(),
            crate::property_atom::AtomId::NONE,
        )
        .expect("check");
        assert_eq!(is_dictionary(prototype, interp.gc_heap()), was_dictionary);
    }

    #[test]
    fn dictionary_redefinition_retires_its_structural_id() {
        let mut interp = crate::Interpreter::new().expect("fixture interpreter bootstrap");
        let mut prototype = interp
            .realm_intrinsics()
            .string_prototype()
            .expect("realm String.prototype");
        assert!(
            is_dictionary(prototype, interp.gc_heap()),
            "a String wrapper prototype stays in dictionary mode"
        );
        let original = shape_id(prototype, interp.gc_heap());

        assert!(
            ordinary_set_data_property(
                &mut prototype,
                interp.gc_heap_mut(),
                "charCodeAt",
                Value::number_i32(1)
            )
            .expect("fixture assignment allocation")
        );
        assert_eq!(
            shape_id(prototype, interp.gc_heap()),
            original,
            "a same-slot value write keeps the key/slot/attribute layout"
        );

        assert!(
            define_own_property(
                prototype,
                interp.gc_heap_mut(),
                "charCodeAt",
                PropertyDescriptor::data(Value::number_i32(2), false, false, true),
            )
            .expect("descriptor fixture allocation")
        );
        assert_ne!(
            shape_id(prototype, interp.gc_heap()),
            original,
            "an in-place attribute change must assign a fresh structural id"
        );
    }

    #[test]
    fn shape_id_prefers_installed_shape() {
        let mut interp = crate::Interpreter::new().expect("fixture interpreter bootstrap");
        let mut o = interp.alloc_bare_object().expect("object");

        interp
            .create_data_property(&mut o, "x", Value::boolean(true))
            .expect("set x");

        let shape_handle = shape(o, interp.gc_heap());
        let installed_shape_id = interp
            .gc_heap()
            .read_payload(shape_handle, shape_body::ShapeBody::id);
        assert_eq!(shape_id(o, interp.gc_heap()), installed_shape_id);
    }

    #[test]
    fn own_property_reads_prefer_installed_shape_offsets() {
        let mut interp = crate::Interpreter::new().expect("fixture interpreter bootstrap");
        let mut o = interp.alloc_bare_object().expect("object");

        interp
            .create_data_property(&mut o, "x", Value::boolean(true))
            .expect("set x");
        interp.gc_heap_mut().edit_current(o, (), |body, ()| {
            dict_clear_keys(body);
        });

        assert_eq!(len(o, interp.gc_heap()), 1);
        assert_eq!(
            get_own(o, interp.gc_heap(), "x"),
            Some(Value::boolean(true))
        );
        assert!(matches!(
            lookup_own(o, interp.gc_heap(), "x"),
            PropertyLookup::Data { value, .. } if value.as_boolean() == Some(true)
        ));
        assert!(get_own_descriptor(o, interp.gc_heap(), "x").is_some());
        let keys: Vec<String> = with_properties(o, interp.gc_heap(), |p| {
            p.keys().map(str::to_string).collect()
        });
        assert_eq!(keys, vec!["x"]);

        assert!(
            ordinary_set_data_property(&mut o, interp.gc_heap_mut(), "x", Value::boolean(false))
                .expect("fixture assignment allocation")
        );

        assert_eq!(
            get_own(o, interp.gc_heap(), "x"),
            Some(Value::boolean(false))
        );
        // The object stays shaped (its hidden class is the count/attribute
        // source), so it carries no materialized per-slot metadata; the own
        // property count comes from the shape.
        assert_eq!(len(o, interp.gc_heap()), 1);
    }

    #[test]
    fn runtime_define_property_advances_shape() {
        let mut interp = crate::Interpreter::new().expect("fixture interpreter bootstrap");
        let mut o = interp.alloc_bare_object().expect("object");
        let descriptor = PartialPropertyDescriptor {
            value: Some(Value::number_i32(42)),
            writable: Some(true),
            enumerable: Some(true),
            configurable: Some(true),
            ..PartialPropertyDescriptor::default()
        };

        assert!(
            interp
                .define_own_property_partial(&mut o, "answer", descriptor)
                .expect("define")
        );

        let shape_handle = shape(o, interp.gc_heap());
        assert_eq!(interp.shape_offset_of(shape_handle, "answer"), Some(0));
        assert_eq!(
            interp
                .gc_heap()
                .read_payload(o, |body| body.dict_key_count()),
            0
        );
    }

    #[test]
    fn runtime_delete_invalidates_shape() {
        let mut interp = crate::Interpreter::new().expect("fixture interpreter bootstrap");
        let mut o = interp.alloc_bare_object().expect("object");

        interp
            .create_data_property(&mut o, "a", Value::boolean(true))
            .expect("set a");
        interp
            .create_data_property(&mut o, "b", Value::null())
            .expect("set b");

        let before = shape(o, interp.gc_heap());
        assert!(!before.is_null());
        assert_eq!(interp.shape_offset_of(before, "b"), Some(1));

        assert!(delete(&mut o, interp.gc_heap_mut(), "a").expect("delete fixture"));

        assert!(is_dictionary(o, interp.gc_heap()));
        assert!(get(o, interp.gc_heap(), "a").is_none());
        assert!(get(o, interp.gc_heap(), "b").is_some_and(|v| v.is_null()));
    }

    #[test]
    fn runtime_store_transition_invalidates_shape() {
        let mut interp = crate::Interpreter::new().expect("fixture interpreter bootstrap");
        let key = intern_fixture_key(interp.gc_heap_mut(), "x");
        let first = interp.alloc_bare_object().expect("first object");

        let transition = capture_store_property_transition(
            first,
            interp.gc_heap_mut(),
            key,
            &Value::boolean(true),
        )
        .expect("transition install");

        assert!(is_dictionary(first, interp.gc_heap()));
        assert_eq!(
            get_own(first, interp.gc_heap(), "x"),
            Some(Value::boolean(true))
        );

        let second = interp.alloc_bare_object().expect("second object");
        assert_eq!(
            shape(second, interp.gc_heap()),
            interp.null_prototype_root()
        );

        assert_eq!(
            transition
                .commit(second, interp.gc_heap_mut(), key, Value::null(),)
                .expect("transition replay allocation"),
            Some(())
        );

        assert!(is_dictionary(second, interp.gc_heap()));
        assert_eq!(get_own(second, interp.gc_heap(), "x"), Some(Value::null()));
    }

    #[test]
    fn raw_set_invalidates_shape_for_new_property() {
        let mut interp = crate::Interpreter::new().expect("fixture interpreter bootstrap");
        let mut o = interp.alloc_bare_object().expect("object");
        assert_eq!(shape(o, interp.gc_heap()), interp.null_prototype_root());

        assert!(
            ordinary_set_data_property(&mut o, interp.gc_heap_mut(), "x", Value::boolean(true))
                .expect("fixture assignment allocation")
        );

        assert!(is_dictionary(o, interp.gc_heap()));
        assert_eq!(
            get_own(o, interp.gc_heap(), "x"),
            Some(Value::boolean(true))
        );
    }

    #[test]
    fn raw_ordinary_set_invalidates_shape_for_new_property() {
        let mut interp = crate::Interpreter::new().expect("fixture interpreter bootstrap");
        let mut o = interp.alloc_bare_object().expect("object");
        assert_eq!(shape(o, interp.gc_heap()), interp.null_prototype_root());

        assert!(
            ordinary_set_data_property(&mut o, interp.gc_heap_mut(), "x", Value::boolean(true))
                .expect("fixture assignment allocation")
        );

        assert!(is_dictionary(o, interp.gc_heap()));
        assert_eq!(
            get_own(o, interp.gc_heap(), "x"),
            Some(Value::boolean(true))
        );
    }

    #[test]
    fn raw_define_property_invalidates_shape_for_new_property() {
        let mut interp = crate::Interpreter::new().expect("fixture interpreter bootstrap");
        let o = interp.alloc_bare_object().expect("object");
        assert_eq!(shape(o, interp.gc_heap()), interp.null_prototype_root());

        assert!(
            define_own_property(
                o,
                interp.gc_heap_mut(),
                "x",
                PropertyDescriptor::data(Value::boolean(true), true, true, true),
            )
            .expect("descriptor fixture allocation")
        );

        assert!(is_dictionary(o, interp.gc_heap()));
        assert_eq!(
            get_own(o, interp.gc_heap(), "x"),
            Some(Value::boolean(true))
        );
    }

    #[test]
    fn raw_define_property_partial_invalidates_shape_for_new_property() {
        let mut interp = crate::Interpreter::new().expect("fixture interpreter bootstrap");
        let mut o = interp.alloc_bare_object().expect("object");
        assert_eq!(shape(o, interp.gc_heap()), interp.null_prototype_root());
        let descriptor = PartialPropertyDescriptor {
            value: Some(Value::boolean(true)),
            writable: Some(true),
            enumerable: Some(true),
            configurable: Some(true),
            ..PartialPropertyDescriptor::default()
        };

        assert!(
            define_own_property_partial(&mut o, interp.gc_heap_mut(), "x", descriptor,)
                .expect("descriptor fixture allocation")
        );

        assert!(is_dictionary(o, interp.gc_heap()));
        assert_eq!(
            get_own(o, interp.gc_heap(), "x"),
            Some(Value::boolean(true))
        );
    }

    #[test]
    fn set_then_get_roundtrip() {
        let mut heap = fresh_heap();
        let mut o = alloc_object_old_for_fixture(&mut heap).unwrap();
        assert!(
            ordinary_set_data_property(&mut o, &mut heap, "x", Value::boolean(true))
                .expect("fixture assignment allocation")
        );
        assert!(get(o, &heap, "x").is_some_and(|v| v.as_boolean() == Some(true)));
    }

    #[test]
    fn atom_lookup_reports_shape_and_slot_metadata() {
        let mut heap = fresh_heap();
        let mut o = alloc_object_old_for_fixture(&mut heap).unwrap();
        assert!(
            define_own_property_in_place(
                &mut o,
                &mut heap,
                "x",
                PropertyDescriptor::data(Value::boolean(true), true, true, true)
            )
            .expect("fixture property allocation")
        );
        let shape = shape_id(o, &heap);
        let key = AtomizedPropertyKey::new(
            crate::property_atom::PropertyAtom::new(
                crate::isolate_names::names_mut(&mut heap).intern("x"),
            ),
            "x",
        );

        let hit = lookup_own_atom(o, &heap, key);

        assert_eq!(
            hit.hit,
            Some(AtomOwnPropertyHit {
                shape_id: shape,
                // Heap-only descriptor construction normalizes the object to
                // dictionary mode (no keyed shape handle).
                shape: ShapeHandle::null(),
                atom_id: key.atom().id(),
                slot: 0,
                is_data: true,
            })
        );
        assert!(matches!(
            hit.lookup,
            PropertyLookup::Data { value, .. } if value.as_boolean() == Some(true)
        ));
    }

    #[test]
    fn atom_slot_guard_rejects_shape_change() {
        let mut heap = fresh_heap();
        let mut o = alloc_object_old_for_fixture(&mut heap).unwrap();
        assert!(
            define_own_property_in_place(
                &mut o,
                &mut heap,
                "x",
                PropertyDescriptor::data(Value::boolean(true), true, true, true)
            )
            .expect("fixture property allocation")
        );
        let key = AtomizedPropertyKey::new(
            crate::property_atom::PropertyAtom::new(
                crate::isolate_names::names_mut(&mut heap).intern("x"),
            ),
            "x",
        );
        let hit = lookup_own_atom(o, &heap, key).hit.expect("atom hit");
        assert_eq!(
            load_own_data_slot_atom(o, &heap, key, hit),
            Some(Value::boolean(true))
        );

        assert!(
            define_own_property_in_place(
                &mut o,
                &mut heap,
                "y",
                PropertyDescriptor::data(Value::null(), true, true, true)
            )
            .expect("fixture property allocation")
        );

        assert_eq!(load_own_data_slot_atom(o, &heap, key, hit), None);
    }

    /// Install one ordinary shape slot through the real transition owner.
    /// Build the actual immutable append; the dictionary-only test helper
    /// intentionally cannot supply this ordinary IC premise.
    fn shaped_data_fixture(
        object: JsObject,
        heap: &mut otter_gc::GcHeap,
        name: &str,
        value: Value,
    ) {
        let key = intern_fixture_key(heap, name);
        append_shaped_data_for_fixture(object, heap, key, value);
    }

    #[test]
    fn raw_atom_add_transition_rejects_unshared_dictionary_shape() {
        let mut heap = fresh_heap();
        let proto = alloc_object_old_for_fixture(&mut heap).unwrap();
        let mut first = alloc_object_old_for_fixture(&mut heap).unwrap();
        set_prototype(&mut first, &mut heap, Some(proto)).expect("set_prototype fixture");
        // Install the proof on an ordinary receiver; the replay target below
        // genuinely enters its own unshared dictionary layout.
        shaped_data_fixture(first, &mut heap, "own", Value::null());
        let key = intern_fixture_key(&mut heap, "x");
        let transition =
            capture_store_property_transition(first, &mut heap, key, &Value::boolean(true))
                .expect("transition install");
        assert!(matches!(
            transition.kind,
            StorePropertyTransitionKind::PrototypeChainMissing { .. }
        ));

        let mut second = alloc_object_old_for_fixture(&mut heap).unwrap();
        set_prototype(&mut second, &mut heap, Some(proto)).expect("set_prototype fixture");
        assert!(
            define_own_property_in_place(
                &mut second,
                &mut heap,
                "own",
                PropertyDescriptor::data(Value::null(), true, true, true)
            )
            .expect("fixture property allocation")
        );
        assert!(is_dictionary(second, &heap));
        assert_eq!(get_own(second, &heap, "own"), Some(Value::null()));
        assert!(
            capture_store_property_transition(second, &mut heap, key, &Value::null()).is_none(),
            "an unshared dictionary cannot supply a new ordinary transition"
        );

        assert_eq!(
            transition
                .commit(second, &mut heap, key, Value::boolean(false),)
                .expect("transition replay allocation"),
            None
        );
        assert_eq!(get_own(second, &heap, "x"), None);
    }

    #[test]
    fn atom_add_transition_rejects_changed_direct_prototype_shape() {
        let mut heap = fresh_heap();
        let mut proto = alloc_object_old_for_fixture(&mut heap).unwrap();
        let mut first = alloc_object_old_for_fixture(&mut heap).unwrap();
        set_prototype(&mut first, &mut heap, Some(proto)).expect("set_prototype fixture");
        let key = intern_fixture_key(&mut heap, "x");
        let transition =
            capture_store_property_transition(first, &mut heap, key, &Value::boolean(true))
                .expect("transition install");
        assert!(
            define_own_property_in_place(
                &mut proto,
                &mut heap,
                "x",
                PropertyDescriptor::data(Value::null(), true, true, true)
            )
            .expect("fixture property allocation")
        );

        let mut second = alloc_object_old_for_fixture(&mut heap).unwrap();
        set_prototype(&mut second, &mut heap, Some(proto)).expect("set_prototype fixture");

        let allocations_before_miss = total_allocations(&mut heap);
        assert_eq!(
            transition
                .commit(second, &mut heap, key, Value::number_f64(1.25),)
                .expect("transition replay allocation"),
            None
        );
        assert_eq!(
            total_allocations(&mut heap),
            allocations_before_miss,
            "a rejected transition replay must not allocate"
        );
    }

    #[test]
    fn atom_add_transition_rejects_deeper_prototype_after_mutation() {
        let mut heap = fresh_heap();
        let mut proto = alloc_object_old_for_fixture(&mut heap).unwrap();
        let mut first = alloc_object_old_for_fixture(&mut heap).unwrap();
        set_prototype(&mut first, &mut heap, Some(proto)).expect("set_prototype fixture");
        let key = intern_fixture_key(&mut heap, "x");
        let transition =
            capture_store_property_transition(first, &mut heap, key, &Value::boolean(true))
                .expect("transition install");
        let deep_proto = alloc_object_old_for_fixture(&mut heap).unwrap();
        set_prototype(&mut proto, &mut heap, Some(deep_proto)).expect("set_prototype fixture");

        let mut second = alloc_object_old_for_fixture(&mut heap).unwrap();
        set_prototype(&mut second, &mut heap, Some(proto)).expect("set_prototype fixture");

        assert_eq!(
            transition
                .commit(second, &mut heap, key, Value::boolean(false),)
                .expect("transition replay allocation"),
            None
        );
    }

    #[test]
    fn raw_atom_add_transition_rejects_unshared_inherited_dictionary_shape() {
        let mut heap = fresh_heap();
        let mut proto = alloc_object_old_for_fixture(&mut heap).unwrap();
        shaped_data_fixture(proto, &mut heap, "x", Value::boolean(true));
        let mut first = alloc_object_old_for_fixture(&mut heap).unwrap();
        set_prototype(&mut first, &mut heap, Some(proto)).expect("set_prototype fixture");
        // Install the proof on an ordinary receiver; the replay target below
        // genuinely enters its own unshared dictionary layout.
        shaped_data_fixture(first, &mut heap, "own", Value::null());
        let source = shape(first, &heap);
        let key = intern_fixture_key(&mut heap, "x");
        let transition =
            capture_store_property_transition(first, &mut heap, key, &Value::boolean(false))
                .expect("transition install");
        assert!(matches!(
            transition.kind,
            StorePropertyTransitionKind::PrototypeWritableData { .. }
        ));

        let mut second = alloc_object_old(&mut heap, source).expect("same actual ordinary shape");
        assert!(
            define_own_property_in_place(
                &mut second,
                &mut heap,
                "own",
                PropertyDescriptor::data(Value::null(), true, true, true)
            )
            .expect("fixture property allocation")
        );
        assert_eq!(
            shape_id(second, &heap),
            transition.from_shape_id,
            "the receiver still satisfies the original ordinary shape proof"
        );
        assert!(
            define_own_property_in_place(
                &mut proto,
                &mut heap,
                "dictionary-marker",
                PropertyDescriptor::data(Value::null(), true, true, true)
            )
            .expect("fixture property allocation")
        );
        assert!(is_dictionary(proto, &heap));
        assert!(!is_dictionary(second, &heap));
        assert!(
            capture_store_property_transition(second, &mut heap, key, &Value::null()).is_none(),
            "an inherited dictionary cannot supply a new ordinary transition"
        );

        assert_eq!(
            transition
                .commit(second, &mut heap, key, Value::null(),)
                .expect("transition replay allocation"),
            None
        );
        assert_eq!(get_own(second, &heap, "x"), None);
        assert_eq!(get_own(proto, &heap, "x"), Some(Value::boolean(true)));
    }

    #[test]
    fn atom_add_transition_rejects_inherited_data_after_writable_change() {
        let mut heap = fresh_heap();
        let proto = alloc_object_old_for_fixture(&mut heap).unwrap();
        shaped_data_fixture(proto, &mut heap, "x", Value::boolean(true));
        let mut first = alloc_object_old_for_fixture(&mut heap).unwrap();
        set_prototype(&mut first, &mut heap, Some(proto)).expect("set_prototype fixture");
        let key = intern_fixture_key(&mut heap, "x");
        let transition =
            capture_store_property_transition(first, &mut heap, key, &Value::boolean(false))
                .expect("transition install");
        assert!(
            define_own_property(
                proto,
                &mut heap,
                "x",
                PropertyDescriptor::data(Value::boolean(true), false, true, true),
            )
            .expect("descriptor fixture allocation")
        );

        let mut second = alloc_object_old_for_fixture(&mut heap).unwrap();
        set_prototype(&mut second, &mut heap, Some(proto)).expect("set_prototype fixture");

        assert_eq!(
            transition
                .commit(second, &mut heap, key, Value::null(),)
                .expect("transition replay allocation"),
            None
        );
    }

    #[test]
    fn atom_add_transition_rejects_inherited_non_writable_data() {
        let mut heap = fresh_heap();
        let proto = alloc_object_old_for_fixture(&mut heap).unwrap();
        assert!(
            define_own_property(
                proto,
                &mut heap,
                "x",
                PropertyDescriptor::data(Value::boolean(true), false, true, true),
            )
            .expect("descriptor fixture allocation")
        );
        let mut receiver = alloc_object_old_for_fixture(&mut heap).unwrap();
        set_prototype(&mut receiver, &mut heap, Some(proto)).expect("set_prototype fixture");
        let key = intern_fixture_key(&mut heap, "x");

        assert!(
            capture_store_property_transition(receiver, &mut heap, key, &Value::null()).is_none()
        );
        assert!(get_own(receiver, &heap, "x").is_none());
    }

    #[test]
    fn shape_id_changes_on_new_property_not_overwrite() {
        let mut heap = fresh_heap();
        let mut o = alloc_object_old_for_fixture(&mut heap).unwrap();
        let empty = shape_id(o, &heap);
        assert!(
            ordinary_set_data_property(&mut o, &mut heap, "x", Value::boolean(true))
                .expect("fixture assignment allocation")
        );
        let with_x = shape_id(o, &heap);
        assert!(
            ordinary_set_data_property(&mut o, &mut heap, "x", Value::boolean(false))
                .expect("fixture assignment allocation")
        );

        assert_ne!(empty, with_x);
        assert_eq!(shape_id(o, &heap), with_x);
    }

    #[test]
    fn missing_key_is_none() {
        let mut heap = fresh_heap();
        let o = alloc_object_old_for_fixture(&mut heap).unwrap();
        assert!(get(o, &heap, "missing").is_none());
    }

    #[test]
    fn insertion_order_is_preserved() {
        let mut heap = fresh_heap();
        let mut o = alloc_object_old_for_fixture(&mut heap).unwrap();
        assert!(
            define_own_property_in_place(
                &mut o,
                &mut heap,
                "a",
                PropertyDescriptor::data(Value::boolean(true), true, true, true)
            )
            .expect("fixture property allocation")
        );
        assert!(
            define_own_property_in_place(
                &mut o,
                &mut heap,
                "b",
                PropertyDescriptor::data(Value::boolean(false), true, true, true)
            )
            .expect("fixture property allocation")
        );
        assert!(
            define_own_property_in_place(
                &mut o,
                &mut heap,
                "c",
                PropertyDescriptor::data(Value::null(), true, true, true)
            )
            .expect("fixture property allocation")
        );
        let keys: Vec<String> =
            with_properties(o, &heap, |p| p.keys().map(str::to_string).collect());
        assert_eq!(keys, vec!["a", "b", "c"]);
    }

    #[test]
    fn integer_index_keys_sort_before_strings() {
        let mut heap = fresh_heap();
        let mut o = alloc_object_old_for_fixture(&mut heap).unwrap();
        assert!(
            define_own_property_in_place(
                &mut o,
                &mut heap,
                "b",
                PropertyDescriptor::data(Value::boolean(true), true, true, true)
            )
            .expect("fixture property allocation")
        );
        assert!(
            define_own_property_in_place(
                &mut o,
                &mut heap,
                "10",
                PropertyDescriptor::data(Value::boolean(true), true, true, true)
            )
            .expect("fixture property allocation")
        );
        assert!(
            define_own_property_in_place(
                &mut o,
                &mut heap,
                "2",
                PropertyDescriptor::data(Value::boolean(true), true, true, true)
            )
            .expect("fixture property allocation")
        );
        assert!(
            define_own_property_in_place(
                &mut o,
                &mut heap,
                "a",
                PropertyDescriptor::data(Value::boolean(true), true, true, true)
            )
            .expect("fixture property allocation")
        );
        assert!(
            define_own_property_in_place(
                &mut o,
                &mut heap,
                "1",
                PropertyDescriptor::data(Value::boolean(true), true, true, true)
            )
            .expect("fixture property allocation")
        );
        assert!(
            define_own_property_in_place(
                &mut o,
                &mut heap,
                "01",
                PropertyDescriptor::data(Value::boolean(true), true, true, true)
            )
            .expect("fixture property allocation")
        );
        assert!(
            define_own_property_in_place(
                &mut o,
                &mut heap,
                "4294967295",
                PropertyDescriptor::data(Value::boolean(true), true, true, true)
            )
            .expect("fixture property allocation")
        );

        let keys: Vec<String> =
            with_properties(o, &heap, |p| p.keys().map(str::to_string).collect());
        assert_eq!(keys, vec!["1", "2", "10", "b", "a", "01", "4294967295"]);
    }

    #[test]
    fn delete_removes_property() {
        let mut heap = fresh_heap();
        let mut o = alloc_object_old_for_fixture(&mut heap).unwrap();
        assert!(
            define_own_property_in_place(
                &mut o,
                &mut heap,
                "x",
                PropertyDescriptor::data(Value::boolean(true), true, true, true)
            )
            .expect("fixture property allocation")
        );
        assert!(delete(&mut o, &mut heap, "x").expect("delete fixture"));
        assert!(get(o, &heap, "x").is_none());
        // §10.1.10 — deleting a missing property still reports
        // success (returns true).
        assert!(delete(&mut o, &mut heap, "x").expect("delete fixture"));
    }

    #[test]
    fn handle_copy_shares_storage() {
        let mut heap = fresh_heap();
        let mut a = alloc_object_old_for_fixture(&mut heap).unwrap();
        let b = a; // Copy
        assert!(
            define_own_property_in_place(
                &mut a,
                &mut heap,
                "x",
                PropertyDescriptor::data(Value::boolean(true), true, true, true)
            )
            .expect("fixture property allocation")
        );
        assert_eq!(a, b);
        assert!(get(b, &heap, "x").is_some_and(|v| v.as_boolean() == Some(true)));
    }

    #[derive(Debug, PartialEq, Eq)]
    struct Counter {
        value: u32,
    }

    impl HostObjectData for Counter {}

    struct WrongHostData(String);

    impl HostObjectData for WrongHostData {}

    #[test]
    fn opaque_page_records_follow_sidecars_and_do_not_alias_restored_owners() {
        use std::rc::Rc;
        struct Record(Rc<()>);
        impl HostObjectData for Record {}
        let mut heap = fresh_heap();
        let token = Rc::new(());
        let before = heap.host_refs().len();
        {
            let scope = otter_gc::HandleScope::new(heap.handle_stack());
            let obj = alloc_host_object_with_roots(&mut heap, Record(token.clone()), &mut |_| {})
                .unwrap();
            let root = scope.local(obj, &heap);
            heap.collect_minor(otter_gc::EmptyRoots).unwrap();
            heap.collect_full(&mut |_| {}).unwrap();
            let obj = root.for_store(&heap);
            assert_eq!(heap.host_refs().len(), before + 1);
            assert!(!restore_host_data(obj, &mut heap, Record(token.clone())).unwrap());
            assert_eq!(heap.host_refs().len(), before + 1);
            with_host_data::<Record, _>(obj, &heap, |record| {
                assert!(Rc::ptr_eq(&record.0, &token))
            })
            .unwrap();
            assert_eq!(Rc::strong_count(&token), 2);
        }
        heap.collect_full(&mut |_| {}).unwrap();
        assert_eq!(Rc::strong_count(&token), 1);
        assert_eq!(heap.host_refs().len(), before);
    }

    #[test]
    fn host_object_data_downcasts_and_mutates() {
        let mut heap = fresh_heap();
        let mut roots = |_visitor: &mut otter_gc::BodyTracer<'_>| {};
        let object =
            alloc_host_object_with_roots(&mut heap, Counter { value: 1 }, &mut roots).unwrap();

        assert_eq!(
            with_host_data::<Counter, _>(object, &heap, |counter| counter.value).unwrap(),
            1
        );
        with_host_data_mut::<Counter, _>(object, &mut heap, |counter| {
            counter.value += 41;
        })
        .unwrap();
        assert_eq!(
            with_host_data::<Counter, _>(object, &heap, |counter| counter.value).unwrap(),
            42
        );
    }

    #[test]
    fn host_object_data_reports_missing_or_wrong_type() {
        let mut heap = fresh_heap();
        let ordinary = alloc_object_old_for_fixture(&mut heap).unwrap();
        assert_eq!(
            with_host_data::<Counter, _>(ordinary, &heap, |_| ()).unwrap_err(),
            HostObjectError::Missing
        );

        let mut roots = |_visitor: &mut otter_gc::BodyTracer<'_>| {};
        let wrong = WrongHostData("not a counter".to_string());
        assert_eq!(wrong.0, "not a counter");
        let object = alloc_host_object_with_roots(&mut heap, wrong, &mut roots).unwrap();
        let err = with_host_data::<Counter, _>(object, &heap, |_| ()).unwrap_err();
        assert!(matches!(err, HostObjectError::TypeMismatch { .. }));
    }

    #[test]
    fn overwrite_does_not_grow_shape() {
        let mut heap = fresh_heap();
        let mut o = alloc_object_old_for_fixture(&mut heap).unwrap();
        assert!(
            define_own_property_in_place(
                &mut o,
                &mut heap,
                "x",
                PropertyDescriptor::data(Value::boolean(true), true, true, true)
            )
            .expect("fixture property allocation")
        );
        let s1 = shape_id(o, &heap);
        assert!(
            ordinary_set_data_property(&mut o, &mut heap, "x", Value::null())
                .expect("fixture assignment allocation")
        );
        let s2 = shape_id(o, &heap);
        assert_eq!(s1, s2);
        assert_eq!(len(o, &heap), 1);
    }

    #[test]
    fn middle_delete_normalizes_and_migration_restores_ordinary_eligibility() {
        let mut interp = crate::Interpreter::new().expect("fixture interpreter bootstrap");
        let mut o = alloc_object_old_for_fixture(interp.gc_heap_mut()).unwrap();
        interp
            .create_data_property(&mut o, "a", Value::boolean(true))
            .unwrap();
        interp
            .create_data_property(&mut o, "b", Value::null())
            .unwrap();
        let before = shape_id(o, interp.gc_heap());
        assert!(supports_fast_property_ic(o, interp.gc_heap()));
        assert!(delete(&mut o, interp.gc_heap_mut(), "a").expect("middle delete"));
        assert_ne!(shape_id(o, interp.gc_heap()), before);
        assert!(!supports_fast_property_ic(o, interp.gc_heap()));
        assert_eq!(len(o, interp.gc_heap()), 1);
        assert!(get(o, interp.gc_heap(), "a").is_none());
        assert!(get(o, interp.gc_heap(), "b").is_some_and(|v| v.is_null()));
        interp.migrate_slow_to_fast(&mut o);
        assert!(
            supports_fast_property_ic(o, interp.gc_heap()),
            "delete leaves no permanent eligibility latch"
        );
        assert_eq!(get(o, interp.gc_heap(), "b"), Some(Value::null()));
    }

    #[test]
    fn delete_middle_preserves_later_dictionary_offsets() {
        let mut heap = fresh_heap();
        let mut o = alloc_object_old_for_fixture(&mut heap).unwrap();
        assert!(
            define_own_property_in_place(
                &mut o,
                &mut heap,
                "locale",
                PropertyDescriptor::data(Value::number_i32(1), true, true, true)
            )
            .expect("fixture property allocation")
        );
        assert!(
            define_own_property_in_place(
                &mut o,
                &mut heap,
                "style",
                PropertyDescriptor::data(Value::number_i32(2), true, true, true)
            )
            .expect("fixture property allocation")
        );
        assert!(
            define_own_property_in_place(
                &mut o,
                &mut heap,
                "type",
                PropertyDescriptor::data(Value::number_i32(3), true, true, true)
            )
            .expect("fixture property allocation")
        );
        assert!(
            define_own_property_in_place(
                &mut o,
                &mut heap,
                "fallback",
                PropertyDescriptor::data(Value::number_i32(4), true, true, true)
            )
            .expect("fixture property allocation")
        );
        assert!(
            define_own_property_in_place(
                &mut o,
                &mut heap,
                "languageDisplay",
                PropertyDescriptor::data(Value::number_i32(5), true, true, true)
            )
            .expect("fixture property allocation")
        );

        assert!(delete(&mut o, &mut heap, "style").expect("delete fixture"));

        assert!(get(o, &heap, "style").is_none());
        assert_eq!(
            get(o, &heap, "type").and_then(|v| v.as_number()),
            Some(NumberValue::from_i32(3))
        );
        assert_eq!(
            get(o, &heap, "fallback").and_then(|v| v.as_number()),
            Some(NumberValue::from_i32(4))
        );
        assert_eq!(
            get(o, &heap, "languageDisplay").and_then(|v| v.as_number()),
            Some(NumberValue::from_i32(5))
        );
    }

    #[test]
    fn overwrite_then_delete_middle_preserves_later_dictionary_offsets() {
        let mut heap = fresh_heap();
        let mut o = alloc_object_old_for_fixture(&mut heap).unwrap();
        assert!(
            define_own_property_in_place(
                &mut o,
                &mut heap,
                "locale",
                PropertyDescriptor::data(Value::number_i32(1), true, true, true)
            )
            .expect("fixture property allocation")
        );
        assert!(
            define_own_property_in_place(
                &mut o,
                &mut heap,
                "style",
                PropertyDescriptor::data(Value::number_i32(2), true, true, true)
            )
            .expect("fixture property allocation")
        );
        assert!(
            define_own_property_in_place(
                &mut o,
                &mut heap,
                "type",
                PropertyDescriptor::data(Value::number_i32(3), true, true, true)
            )
            .expect("fixture property allocation")
        );
        assert!(
            define_own_property_in_place(
                &mut o,
                &mut heap,
                "fallback",
                PropertyDescriptor::data(Value::number_i32(4), true, true, true)
            )
            .expect("fixture property allocation")
        );
        assert!(
            define_own_property_in_place(
                &mut o,
                &mut heap,
                "languageDisplay",
                PropertyDescriptor::data(Value::number_i32(5), true, true, true)
            )
            .expect("fixture property allocation")
        );

        assert!(
            ordinary_set_data_property(&mut o, &mut heap, "style", Value::number_i32(20))
                .expect("fixture assignment allocation")
        );
        assert!(
            ordinary_set_data_property(&mut o, &mut heap, "style", Value::number_i32(2))
                .expect("fixture assignment allocation")
        );
        assert!(delete(&mut o, &mut heap, "style").expect("delete fixture"));

        assert!(get(o, &heap, "style").is_none());
        assert_eq!(
            get(o, &heap, "type").and_then(|v| v.as_number()),
            Some(NumberValue::from_i32(3))
        );
        assert_eq!(
            get(o, &heap, "fallback").and_then(|v| v.as_number()),
            Some(NumberValue::from_i32(4))
        );
        assert_eq!(
            get(o, &heap, "languageDisplay").and_then(|v| v.as_number()),
            Some(NumberValue::from_i32(5))
        );
    }

    #[test]
    fn sequential_middle_deletes_preserve_later_dictionary_offsets() {
        let mut heap = fresh_heap();
        let mut o = alloc_object_old_for_fixture(&mut heap).unwrap();
        assert!(
            define_own_property_in_place(
                &mut o,
                &mut heap,
                "locale",
                PropertyDescriptor::data(Value::number_i32(1), true, true, true)
            )
            .expect("fixture property allocation")
        );
        assert!(
            define_own_property_in_place(
                &mut o,
                &mut heap,
                "style",
                PropertyDescriptor::data(Value::number_i32(2), true, true, true)
            )
            .expect("fixture property allocation")
        );
        assert!(
            define_own_property_in_place(
                &mut o,
                &mut heap,
                "type",
                PropertyDescriptor::data(Value::number_i32(3), true, true, true)
            )
            .expect("fixture property allocation")
        );
        assert!(
            define_own_property_in_place(
                &mut o,
                &mut heap,
                "fallback",
                PropertyDescriptor::data(Value::number_i32(4), true, true, true)
            )
            .expect("fixture property allocation")
        );
        assert!(
            define_own_property_in_place(
                &mut o,
                &mut heap,
                "languageDisplay",
                PropertyDescriptor::data(Value::number_i32(5), true, true, true)
            )
            .expect("fixture property allocation")
        );

        assert!(delete(&mut o, &mut heap, "style").expect("delete fixture"));
        assert_eq!(
            get(o, &heap, "type").and_then(|v| v.as_number()),
            Some(NumberValue::from_i32(3))
        );
        assert_eq!(
            get(o, &heap, "fallback").and_then(|v| v.as_number()),
            Some(NumberValue::from_i32(4))
        );
        assert!(delete(&mut o, &mut heap, "type").expect("delete fixture"));

        assert!(get(o, &heap, "style").is_none());
        assert!(get(o, &heap, "type").is_none());
        assert_eq!(
            get(o, &heap, "fallback").and_then(|v| v.as_number()),
            Some(NumberValue::from_i32(4))
        );
        assert_eq!(
            get(o, &heap, "languageDisplay").and_then(|v| v.as_number()),
            Some(NumberValue::from_i32(5))
        );
    }

    #[test]
    fn sequential_middle_deletes_preserve_later_offsets_without_tail_optional() {
        let mut heap = fresh_heap();
        let mut o = alloc_object_old_for_fixture(&mut heap).unwrap();
        assert!(
            define_own_property_in_place(
                &mut o,
                &mut heap,
                "locale",
                PropertyDescriptor::data(Value::number_i32(1), true, true, true)
            )
            .expect("fixture property allocation")
        );
        assert!(
            define_own_property_in_place(
                &mut o,
                &mut heap,
                "style",
                PropertyDescriptor::data(Value::number_i32(2), true, true, true)
            )
            .expect("fixture property allocation")
        );
        assert!(
            define_own_property_in_place(
                &mut o,
                &mut heap,
                "type",
                PropertyDescriptor::data(Value::number_i32(3), true, true, true)
            )
            .expect("fixture property allocation")
        );
        assert!(
            define_own_property_in_place(
                &mut o,
                &mut heap,
                "fallback",
                PropertyDescriptor::data(Value::number_i32(4), true, true, true)
            )
            .expect("fixture property allocation")
        );

        assert!(delete(&mut o, &mut heap, "style").expect("delete fixture"));
        assert!(delete(&mut o, &mut heap, "type").expect("delete fixture"));

        assert!(get(o, &heap, "style").is_none());
        assert!(get(o, &heap, "type").is_none());
        assert_eq!(
            get(o, &heap, "fallback").and_then(|v| v.as_number()),
            Some(NumberValue::from_i32(4))
        );
    }

    #[test]
    fn overwrite_between_middle_deletes_preserves_later_dictionary_offsets() {
        let mut heap = fresh_heap();
        let mut o = alloc_object_old_for_fixture(&mut heap).unwrap();
        assert!(
            define_own_property_in_place(
                &mut o,
                &mut heap,
                "locale",
                PropertyDescriptor::data(Value::number_i32(1), true, true, true)
            )
            .expect("fixture property allocation")
        );
        assert!(
            define_own_property_in_place(
                &mut o,
                &mut heap,
                "style",
                PropertyDescriptor::data(Value::number_i32(2), true, true, true)
            )
            .expect("fixture property allocation")
        );
        assert!(
            define_own_property_in_place(
                &mut o,
                &mut heap,
                "type",
                PropertyDescriptor::data(Value::number_i32(3), true, true, true)
            )
            .expect("fixture property allocation")
        );
        assert!(
            define_own_property_in_place(
                &mut o,
                &mut heap,
                "fallback",
                PropertyDescriptor::data(Value::number_i32(4), true, true, true)
            )
            .expect("fixture property allocation")
        );

        assert!(delete(&mut o, &mut heap, "style").expect("delete fixture"));
        assert!(
            ordinary_set_data_property(&mut o, &mut heap, "type", Value::number_i32(30))
                .expect("fixture assignment allocation")
        );
        assert!(
            ordinary_set_data_property(&mut o, &mut heap, "type", Value::number_i32(3))
                .expect("fixture assignment allocation")
        );
        assert_eq!(
            get(o, &heap, "fallback").and_then(|v| v.as_number()),
            Some(NumberValue::from_i32(4))
        );
        assert!(delete(&mut o, &mut heap, "type").expect("delete fixture"));

        assert!(get(o, &heap, "style").is_none());
        assert!(get(o, &heap, "type").is_none());
        assert_eq!(
            get(o, &heap, "fallback").and_then(|v| v.as_number()),
            Some(NumberValue::from_i32(4))
        );
    }

    #[test]
    fn define_property_with_default_attrs() {
        let mut heap = fresh_heap();
        let o = alloc_object_old_for_fixture(&mut heap).unwrap();
        let desc = PropertyDescriptor::data(Value::boolean(true), false, false, false);
        assert!(
            define_own_property(o, &mut heap, "x", desc).expect("descriptor fixture allocation")
        );
        let got = get_own_descriptor(o, &heap, "x").unwrap();
        assert!(got.is_data());
        assert!(!got.writable());
        assert!(!got.enumerable());
        assert!(!got.configurable());
    }

    #[test]
    fn define_property_rejects_non_configurable_kind_change() {
        let mut heap = fresh_heap();
        let o = alloc_object_old_for_fixture(&mut heap).unwrap();
        define_own_property(
            o,
            &mut heap,
            "x",
            PropertyDescriptor::data(Value::boolean(true), true, true, false),
        )
        .expect("descriptor fixture allocation");
        // Try to switch the data slot to an accessor — must fail.
        let accessor = PropertyDescriptor::accessor(None, None, true, false);
        assert!(
            !define_own_property(o, &mut heap, "x", accessor)
                .expect("descriptor fixture allocation")
        );
    }

    #[test]
    fn ordinary_set_data_property_preserves_existing_attrs() {
        let mut heap = fresh_heap();
        let mut o = alloc_object_old_for_fixture(&mut heap).unwrap();
        assert!(
            define_own_property(
                o,
                &mut heap,
                "x",
                PropertyDescriptor::data(Value::boolean(false), true, false, false),
            )
            .expect("descriptor fixture allocation")
        );

        assert!(
            ordinary_set_data_property(&mut o, &mut heap, "x", Value::boolean(true))
                .expect("fixture assignment allocation")
        );

        let got = get_own_descriptor(o, &heap, "x").unwrap();
        assert!(get(o, &heap, "x").is_some_and(|v| v.as_boolean() == Some(true)));
        assert!(got.writable());
        assert!(!got.enumerable());
        assert!(!got.configurable());
    }

    #[test]
    fn ordinary_set_data_property_rejects_non_writable_data() {
        let mut heap = fresh_heap();
        let mut o = alloc_object_old_for_fixture(&mut heap).unwrap();
        assert!(
            define_own_property(
                o,
                &mut heap,
                "x",
                PropertyDescriptor::data(Value::boolean(false), false, true, true),
            )
            .expect("descriptor fixture allocation")
        );

        assert!(
            !ordinary_set_data_property(&mut o, &mut heap, "x", Value::boolean(true))
                .expect("fixture assignment allocation")
        );

        assert!(get(o, &heap, "x").is_some_and(|v| v.as_boolean() == Some(false)));
    }

    #[test]
    fn ordinary_set_data_property_respects_extensibility_for_new_keys() {
        let mut heap = fresh_heap();
        let mut o = alloc_object_old_for_fixture(&mut heap).unwrap();

        assert!(
            ordinary_set_data_property(&mut o, &mut heap, "x", Value::null())
                .expect("fixture assignment allocation")
        );
        assert!(get(o, &heap, "x").is_some_and(|v| v.is_null()));

        prevent_extensions(&mut o, &mut heap).expect("prevent_extensions fixture");
        assert!(
            !ordinary_set_data_property(&mut o, &mut heap, "y", Value::boolean(true))
                .expect("fixture assignment allocation")
        );
        assert!(get(o, &heap, "y").is_none());
    }

    #[test]
    fn freeze_makes_object_non_writable() {
        let mut heap = fresh_heap();
        let mut o = alloc_object_old_for_fixture(&mut heap).unwrap();
        assert!(
            define_own_property_in_place(
                &mut o,
                &mut heap,
                "x",
                PropertyDescriptor::data(Value::boolean(true), true, true, true)
            )
            .expect("fixture property allocation")
        );
        freeze(&mut o, &mut heap).expect("freeze fixture");
        assert!(is_frozen(o, &heap));
        assert!(is_sealed(o, &heap));
        assert!(!is_extensible(o, &heap));
        // `set` is the construction-time path that doesn't honour
        // attribute flags, so it doesn't apply here. The dispatch
        // layer reaches this through `resolve_set`.
        match resolve_set(o, &heap, "x") {
            SetOutcome::Reject {
                reason: SetRejectReason::NonWritable,
            } => {}
            other => panic!("expected NonWritable rejection, got {other:?}"),
        }
    }

    #[test]
    fn seal_blocks_new_properties() {
        let mut heap = fresh_heap();
        let mut o = alloc_object_old_for_fixture(&mut heap).unwrap();
        assert!(
            define_own_property_in_place(
                &mut o,
                &mut heap,
                "a",
                PropertyDescriptor::data(Value::null(), true, true, true)
            )
            .expect("fixture property allocation")
        );
        seal(&mut o, &mut heap).expect("seal fixture");
        assert!(is_sealed(o, &heap));
        assert!(!is_frozen(o, &heap));
        match resolve_set(o, &heap, "b") {
            SetOutcome::Reject {
                reason: SetRejectReason::NonExtensible,
            } => {}
            other => panic!("expected NonExtensible rejection, got {other:?}"),
        }
    }

    #[test]
    fn delete_respects_configurable() {
        let mut heap = fresh_heap();
        let mut o = alloc_object_old_for_fixture(&mut heap).unwrap();
        define_own_property(
            o,
            &mut heap,
            "x",
            PropertyDescriptor::data(Value::boolean(true), true, true, false),
        )
        .expect("descriptor fixture allocation");
        assert!(!delete(&mut o, &mut heap, "x").expect("delete fixture"));
        assert!(get(o, &heap, "x").is_some());
    }

    #[test]
    fn transactional_delete_is_identity_guarded_and_ignores_configurable() {
        let mut heap = fresh_heap();
        let mut cache = alloc_object_old_for_fixture(&mut heap).unwrap();
        let record = alloc_object_old_for_fixture(&mut heap).unwrap();
        let replacement = alloc_object_old_for_fixture(&mut heap).unwrap();
        let record_value = Value::object(record);
        let replacement_value = Value::object(replacement);

        define_own_property(
            cache,
            &mut heap,
            "module",
            PropertyDescriptor::data(record_value, true, true, false),
        )
        .expect("descriptor fixture allocation");
        assert!(
            delete_if_same_data(&mut cache, &mut heap, "module", record_value)
                .expect("delete_if_same_data fixture")
        );
        assert!(get(cache, &heap, "module").is_none());

        assert!(
            ordinary_set_data_property(&mut cache, &mut heap, "module", replacement_value)
                .expect("fixture assignment allocation")
        );
        assert!(
            !delete_if_same_data(&mut cache, &mut heap, "module", record_value)
                .expect("delete_if_same_data fixture")
        );
        assert_eq!(get(cache, &heap, "module"), Some(replacement_value));
    }

    #[test]
    fn delete_symbol_missing_key_succeeds() {
        let mut heap = fresh_heap();
        let o = alloc_object_old_for_fixture(&mut heap).unwrap();
        let sym = JsSymbol::new(&mut heap, None).unwrap();
        assert!(delete_symbol(&mut { o }, &mut heap, sym).expect("delete"));
    }
}

/// Resolve one logical slot against the exact immutable shape layout.
pub(crate) fn field_location(shape: ShapeHandle, slot: u32) -> FieldLocation {
    shape_body::field_location(shape, slot)
        .unwrap_or_else(|| FieldLocation::for_slot(slot, shape_body::inline_capacity_of(shape)))
}

/// Resolve a dictionary or shaped object's immutable prefix layout.
pub(crate) fn field_location_at(
    object: JsObject,
    heap: &impl crate::heap_read::HeapRead,
    slot: u32,
) -> FieldLocation {
    field_location(self::shape(object, heap), slot)
}

#[cfg(test)]
#[path = "object/error_stack_source_tests.rs"]
mod error_stack_source_tests;

impl crate::heap_read::RootData for SlotMeta {}
impl crate::heap_read::RootData for ShapeId {}
impl crate::heap_read::RootData for NumberValue {}

impl crate::heap_read::RootData for Vec<usize> {}
