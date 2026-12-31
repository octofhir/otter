//! Publish ordinary objects, host objects and constructor receivers.
//!
//! # Contents
//! - [ObjectInit] fills the inline bank before birth tracing.
//! - [alloc_register_object] consumes verified literal operands in source order.
//! - [allocate_shape_slots] installs the overflow suffix before the owner.
//! - [alloc_constructor_receiver] reserves constructor stores without observing placeholders.
//! - [alloc_host_body] installs traced data and releases an unpublished sidecar on failure.
//!
//! # Invariants
//! A register loan ends before any collecting allocation. The same pending
//! cells feed a wide object's suffix, inline bank and field observations.
//! A constructor can discard a speculative layout on refusal. A required
//! allocation propagates failure without publishing a partial receiver.
//!
//! # See also
//! [super::slot_slab] owns out-of-line words. [super::field_type] observes
//! actual fields only after successful placement.

#![forbid(unsafe_code)]

use super::*;
use crate::literal_allocation::LiteralRegisters;
use otter_gc::{
    OutOfMemory, SitePlacement,
    heap::{SlabPayload, SlabWriter},
};
use std::cell::Cell;

/// Inputs for one complete physical prefix. Collecting allocations read
/// their rooted values after admission. Noncollecting placements consume
/// the inline prefix from a slice or a verified register list.
enum ObjectInit<'a> {
    Empty,
    PendingReceiver,
    Rooted(&'a [Cell<Value>]),
    Inline(&'a [Value]),
    Registers(LiteralRegisters<'a>),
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

pub(super) fn debug_assert_object_shape_handle(shape: ShapeHandle, context: &str) {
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
) -> Result<JsObject, OutOfMemory> {
    heap.alloc_inline_storage_at_site(
        body,
        SitePlacement::Young(0),
        external_visit,
        ObjectInput(ObjectInit::Empty),
    )
}

/// Allocate an old-space object for raw GC fixtures.
///
/// Production VM allocation paths must use stack/runtime/native root contracts.
#[cfg(test)]
pub(crate) fn alloc_object_old_for_fixture(heap: &mut GcHeap) -> Result<JsObject, OutOfMemory> {
    let root = fixture_root_shape(heap)?;
    alloc_object_old(heap, root)
}

/// The heap's `null`-prototype root for raw GC fixtures, created and
/// installed on a heap no interpreter owns.
#[cfg(test)]
pub(crate) fn fixture_root_shape(heap: &mut GcHeap) -> Result<ShapeHandle, OutOfMemory> {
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
) -> Result<JsObject, OutOfMemory> {
    let root = fixture_root_shape(heap)?;
    alloc_object_with_roots(heap, root, external_visit)
}

/// Allocate an empty object directly in non-moving old space.
///
/// For permanent singleton roots — the realm global object — that live for
/// the whole isolate. Pinning them in old space keeps every handle stable
/// across young scavenges and avoids copying a large, long-lived object on
/// every minor collection. The pending body owns its root shape during admission.
pub(crate) fn alloc_object_old(
    heap: &mut GcHeap,
    root: ShapeHandle,
) -> Result<JsObject, OutOfMemory> {
    heap.alloc_old_inline_storage(
        empty_object_body(root),
        &mut |_| {},
        ObjectInput(ObjectInit::Empty),
    )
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
) -> Result<JsObject, OutOfMemory> {
    alloc_object_body_with_roots(heap, empty_object_body(root), external_visit)
}

/// Allocate a fresh empty dictionary-mode object with a `null` prototype:
/// the heap-only allocation, for callers without a shape runtime to take
/// transitions through.
pub(crate) fn alloc_dictionary_object_with_roots(
    heap: &mut GcHeap,
    external_visit: &mut PendingRoots<'_>,
) -> Result<JsObject, OutOfMemory> {
    let shape = shape_body::dictionary_of(shape_body::null_root(heap));
    alloc_object_with_roots(heap, shape, external_visit)
}

/// Allocate a non-extensible property bag directly in its final shape.
/// Shape preparation and object allocation share the same pending roots.
pub(crate) fn alloc_non_extensible_dictionary(
    heap: &mut GcHeap,
    external_visit: &mut PendingRoots<'_>,
) -> Result<JsObject, OutOfMemory> {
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
) -> Result<JsObject, OutOfMemory> {
    let count = shape_property_count(shape, heap) as usize;
    allocate_shape_slots(
        heap,
        shape,
        count,
        &mut [],
        SitePlacement::Young(0),
        external_visit,
    )
}

/// Register-backed placement needs no staging buffer when the object fits
/// in the nursery. A miss transfers all inputs to the rooted allocator once.
pub(crate) fn alloc_register_object(
    heap: &mut GcHeap,
    shape: ShapeHandle,
    fields: LiteralRegisters<'_>,
    placement: SitePlacement,
) -> Result<JsObject, crate::VmError> {
    let count = fields.len();
    if count != shape_body::property_count_of(shape) as usize {
        return Err(crate::VmError::InvalidOperand);
    }
    if count <= shape_body::inline_capacity_of(shape)
        && let Ok(object) = heap.try_alloc_inline_storage_no_collect(
            empty_object_body(shape),
            placement,
            ObjectInput(ObjectInit::Registers(fields)),
        )
    {
        field_type::seed(heap, shape, count, |slot| fields.value(slot as usize));
        return Ok(object);
    }
    let mut values: SmallVec<[Value; 8]> = fields.iter().collect();
    Ok(allocate_shape_slots(
        heap,
        shape,
        count,
        &mut values,
        placement,
        &mut |_| {},
    )?)
}

/// Materialized callers supply exactly one value per visible data field.
pub(crate) fn alloc_object_with_shape_and_values_roots(
    heap: &mut GcHeap,
    shape: ShapeHandle,
    values: &mut [Value],
    placement: SitePlacement,
    external_visit: &mut PendingRoots<'_>,
) -> Result<JsObject, OutOfMemory> {
    debug_assert_eq!(shape_property_count(shape, heap) as usize, values.len());
    allocate_shape_slots(heap, shape, values.len(), values, placement, external_visit)
}

/// Hold a single bank of mutable roots through both admissions. The suffix
/// receives only its own cells. The initialization of an omitted bank seeds
/// undefined directly, without a subsequent observation pass.
fn allocate_shape_slots(
    heap: &mut GcHeap,
    shape: ShapeHandle,
    count: usize,
    values: &mut [Value],
    placement: SitePlacement,
    external_visit: &mut PendingRoots<'_>,
) -> Result<JsObject, OutOfMemory> {
    debug_assert!(values.is_empty() || values.len() == count);
    let capacity = shape_body::inline_capacity_of(shape);
    let cells = Cell::from_mut(values).as_slice_of_cells();
    let (inline, tail) = cells.split_at(capacity.min(cells.len()));
    let mut shape = shape;
    let mut visit = |visitor: &mut BodyTracer<'_>| {
        external_visit(visitor);
        for cell in cells {
            Value::trace_body_cell(cell, visitor);
        }
    };
    let slab = if count > capacity {
        slot_slab::SlotInit::Values(tail).allocate(heap, count - capacity, &mut |visitor| {
            visit(visitor);
            visitor.handle(&mut shape);
        })?
    } else {
        slot_slab::SlotSlabHandle::null()
    };
    let mut body = empty_object_body(shape);
    body.slab = slab;
    let input = if cells.is_empty() {
        ObjectInit::Empty
    } else {
        ObjectInit::Rooted(inline)
    };
    let object =
        heap.alloc_inline_storage_at_site(body, placement, &mut visit, ObjectInput(input))?;
    if !cells.is_empty() {
        field_type::seed(heap, shape, count, |slot| cells[slot as usize].get());
    }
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
) -> Result<JsObject, OutOfMemory> {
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
) -> Result<JsObject, OutOfMemory> {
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
) -> Result<JsObject, OutOfMemory> {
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
) -> Result<JsObject, OutOfMemory> {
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
) -> Result<JsObject, OutOfMemory> {
    alloc_host_body(
        heap,
        shape,
        HostData::Traced(Box::new(Traced(data))),
        external_visit,
    )
}

/// The caller retains its family and prototype throughout admission.
/// Both the exact root and its prepared descendants are pinned shapes.
pub(crate) fn alloc_constructor_receiver(
    heap: &mut GcHeap,
    root: ShapeHandle,
    prepared: Option<ShapeHandle>,
    reserved: usize,
) -> Result<JsObject, OutOfMemory> {
    debug_assert_eq!(shape_body::property_count_of(root), 0);
    let shape = prepared.unwrap_or(root);
    let inline = shape_body::inline_capacity_of(shape);
    debug_assert_eq!(inline, shape_body::inline_capacity_of(root));
    let mut body = empty_object_body(shape);
    let slots = reserved.max(shape_body::property_count_of(shape) as usize);
    let allocate = |heap: &mut GcHeap, body| {
        heap.alloc_inline_storage_at_site(
            body,
            SitePlacement::Young(0),
            &mut |_| {},
            ObjectInput(ObjectInit::PendingReceiver),
        )
    };
    if slots <= inline {
        return allocate(heap, body);
    }

    // Only the proven suffix is needed. Future unplanned appends use
    // ordinary geometric growth. Trace the final shape until the pending
    // body takes over its edges.
    let result = slot_slab::alloc_slot_slab(heap, slots - inline, &mut |trace| {
        trace.handle(&mut body.shape);
    })
    .and_then(|slab| {
        body.slab = slab;
        allocate(heap, body)
    });
    match result {
        // Either the slab itself was refused, or retaining it left no room
        // for the body. It is now unreachable. Ordinary stores may grow a
        // bare receiver later, with the original instruction's error timing.
        Err(_) if prepared.is_some() => allocate(heap, empty_object_body(root)),
        other => other,
    }
}
