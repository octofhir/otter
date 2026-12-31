//! Rooted immutable object-state preparation and publication.
//!
//! # Contents
//! - `prepare_state_shape` interns one rooted immutable lineage in a new state.
//! - `install_state_shape` publishes a prepared same-geometry variant.
//! - `transition_state` is the heap-only rooted state-mutation owner.
//!
//! # Invariants
//! - No allocation occurs inside an object/shape payload borrow.
//! - Existing cells retain capacity, field numbering and descriptor authority.
//! - Provisional state and acquired prototype role are monotonic within a family.
//! - Source and partial result are rooted through actual collections. Moving key
//!   handles are read from source shapes after each allocating operation.
//! - Allocation failure propagates before publication; no cap bypass is used.
//! - Prototype validity is retired before publication; state lives only in shape.
//!
//! # See also
//! - `super::shape_interner` owns state variants and canonical append identity.
//! - `crate::interp::shapes` prepares descriptor variants using the same roots.

#![forbid(unsafe_code)]

use super::{JsObject, ShapeHandle, ShapeState, shape_body};
use crate::heap_read::CurrentMutation as _;
use crate::heap_read::CurrentPayload as _;
use crate::heap_read::RootCurrent as _;
use otter_gc::{GcHeap, HandleScope, heap::PendingRoots};

pub(super) fn prepare_state_shape(
    heap: &mut GcHeap,
    source: ShapeHandle,
    state: ShapeState,
    external_visit: &mut PendingRoots<'_>,
) -> Result<ShapeHandle, otter_gc::OutOfMemory> {
    super::shape_interner::ShapeInterner::state_with_roots(heap, source, state, external_visit)
}

pub(super) fn prepare_state_shape_uncached(
    heap: &mut GcHeap,
    source: ShapeHandle,
    state: ShapeState,
    external_visit: &mut PendingRoots<'_>,
) -> Result<ShapeHandle, otter_gc::OutOfMemory> {
    let (current, capacity, prototype, count) = heap.read_payload(source, |body| {
        (
            body.state(),
            body.inline_capacity(),
            body.prototype(),
            body.property_count(),
        )
    });
    assert_eq!(
        current.is_dictionary(),
        state.is_dictionary(),
        "state changes preserve storage"
    );
    assert!(
        !current.is_provisional() || state.is_provisional(),
        "a provisional lineage is never finalized in place"
    );
    assert!(
        !current.is_prototype() || state.is_prototype(),
        "prototype role is monotonic"
    );
    if current == state {
        return Ok(source);
    }
    // Capture only non-moving shapes. Reload each moving key from its
    // defining shape when replaying the path after root allocation.
    let mut nodes = Vec::with_capacity(count as usize);
    let mut cursor = source;
    for _ in 0..count {
        nodes.push(cursor);
        cursor = heap.read_payload(cursor, shape_body::ShapeBody::parent);
    }
    let scope = HandleScope::new(heap.handle_stack());
    let _source = scope.local(source, heap);
    let root_state = state.with_dictionary(false);
    let root = if !current.is_provisional() {
        super::heap_instance_root(
            super::object_prototype_of_shape(prototype),
            heap,
            capacity,
            root_state,
            external_visit,
        )?
    } else {
        // Constructor families own provisional roots. A state mutation cannot
        // merge sampling families or keep an old family through the root cache.
        super::shape_interner::ShapeInterner::new_root(
            heap,
            prototype,
            capacity,
            ShapeHandle::null(),
            root_state,
            external_visit,
        )?
    };
    if current.is_dictionary() {
        return Ok(heap.read_payload(root, |body| body.dictionary(root)));
    }
    // The interner pins the parent before its first allocating miss. Hits
    // and the key read below cannot collect. No previous result needs a
    // separate slot because each child strongly retains its parent.
    let mut result = root;
    for node in nodes.into_iter().rev() {
        // Shapes do not move; the rooted source keeps this chain alive. Its
        // key slot was rewritten by any collection during root preparation.
        let (key, atom, flags, accessor) = heap.read_payload(node, |body| {
            (
                body.transition_key(),
                body.transition_atom(),
                body.own_flags(),
                body.own_is_accessor(),
            )
        });
        let (next, _) = super::shape_interner::ShapeInterner::child_atom_with_roots(
            heap,
            result,
            key,
            atom,
            flags,
            accessor,
            external_visit,
        )?;
        result = next;
    }
    Ok(result)
}

pub(super) fn install_state_shape(object: JsObject, heap: &mut GcHeap, shape: ShapeHandle) {
    let (capacity, dictionary) =
        heap.read_payload(shape, |body| (body.inline_capacity(), body.is_dictionary()));
    let retained = heap.store_with(
        object,
        shape,
        (capacity, dictionary),
        |body, shape, (capacity, dictionary)| {
            assert_eq!(
                body.inline_capacity(),
                capacity,
                "state transition changed footprint"
            );
            assert_eq!(
                body.is_dictionary(),
                dictionary,
                "state transition changed storage"
            );
            if body.shape != shape {
                body.invalidate_prototype_proofs();
            }
            body.adopt_lineage(shape)
        },
    );
    retained.observe(heap, object);
}

pub(super) fn transition_state(
    object: &mut JsObject,
    heap: &mut GcHeap,
    state: ShapeState,
) -> Result<(), otter_gc::OutOfMemory> {
    let source = super::shape(*object, heap);
    let prepared = super::with_rooted_receiver(object, heap, |heap, _| {
        prepare_state_shape(heap, source, state, &mut |_| {})
    })?;
    install_state_shape(*object, heap, prepared);
    Ok(())
}
