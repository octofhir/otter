//! Place a constructor receiver or object literal directly in its entry layout.
//!
//! # Contents
//! - [try_alloc_initialized_receiver] publishes a complete inline value bank
//!   from a live argument window without a safepoint.
//! - [try_alloc_register_object] consumes live registers in source order.
//! - [alloc_constructor_receiver] separates visible base fields from capacity
//!   reserved for later stores by the base or derived constructor.
//!
//! # Invariants
//! - No register loan survives publication. Field observations precede any
//!   aliased destination write and follow successful placement.
//! - A prepared shape is the complete, absence-checked store-only prefix.
//!   Before a read can occur its stores replace every placeholder.
//! - A suffix is initialized before allocating the body. The pending body
//!   traces both shape and slab through admission. No intermediate receiver
//!   exists, so no transition leaves the root shape or invalidates its users.
//! - A speculative suffix refusal can only produce a bare root. A reservation
//!   required by ordinary construction propagates failure.
//!
//! # See also
//! - [crate::constructor_fast_path] validates the source writes.
//! - [super::ObjectBody] owns pending tracing and physical initialization.

#![forbid(unsafe_code)]

use super::{
    JsObject, ObjectInit, ObjectInput, ShapeHandle, empty_object_body, shape_body, slot_slab,
};
use otter_gc::{GcHeap, OutOfMemory, SitePlacement};

/// Allocate and initialize a complete inline receiver in one nursery
/// placement. The caller owns the prevalidated field observers. A refusal
/// publishes neither an object nor any observations.
pub(crate) fn try_alloc_initialized_receiver(
    heap: &mut GcHeap,
    shape: ShapeHandle,
    values: &[crate::Value],
) -> Option<JsObject> {
    place(
        heap,
        shape,
        SitePlacement::Young(0),
        values.len(),
        ObjectInit::Inline(values),
    )
}

/// The wordcode verifier checked every source. The object initializer reads
/// the caller directly. No separate argument array or rooting pass is needed.
pub(crate) fn try_alloc_register_object(
    heap: &mut GcHeap,
    shape: ShapeHandle,
    placement: SitePlacement,
    values: crate::literal_allocation::LiteralRegisters<'_>,
) -> Option<JsObject> {
    let object = place(
        heap,
        shape,
        placement,
        values.len(),
        ObjectInit::Registers(values),
    )?;
    super::field_type::seed(heap, shape, values.len(), |slot| {
        values.value(slot as usize)
    });
    Some(object)
}

fn place(
    heap: &mut GcHeap,
    shape: ShapeHandle,
    placement: SitePlacement,
    count: usize,
    input: ObjectInit<'_>,
) -> Option<JsObject> {
    if count > shape_body::inline_capacity_of(shape)
        || count != shape_body::property_count_of(shape) as usize
    {
        return None;
    }
    heap.try_alloc_inline_storage_no_collect(
        empty_object_body(shape),
        placement,
        ObjectInput(input),
    )
    .ok()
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
