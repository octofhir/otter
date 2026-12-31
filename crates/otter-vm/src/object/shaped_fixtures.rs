//! Ordinary shape premises for heap-only inline-cache regression fixtures.
//!
//! # Contents
//! - `append_shaped_data_for_fixture` builds and publishes an actual child shape.
//!
//! # Invariants
//! - The raw dictionary transition fixture stays a separate deliberate refusal.
//! - Receivers are non-moving old fixture cells and remain rooted during allocation.
//! - Inputs are immediate primitives; no unrooted moving value crosses allocation.
//! - The production shape allocator and transition installer own all publication.
//!
//! # See also
//! - `super::shape_transition` implements the real replay contracts.

use super::{JsObject, PropertyFlags, shape};
use crate::Value;
use crate::heap_read::RootCurrent as _;
use crate::property_atom::AtomizedPropertyKey;
use crate::string::alloc_flat_string_body_with_roots;
use otter_gc::GcHeap;
use otter_gc::raw::LocalTransfer as _;

pub(crate) fn append_shaped_data_for_fixture(
    mut object: JsObject,
    heap: &mut GcHeap,
    key: AtomizedPropertyKey<'_>,
    mut value: Value,
) {
    assert!(
        value.as_number().is_some()
            || value.as_boolean().is_some()
            || value.is_null()
            || value.is_undefined(),
        "fixture inputs are immediate"
    );
    assert!(!super::is_dictionary(object, heap));
    let scope = otter_gc::HandleScope::new(heap.handle_stack());
    let receiver = scope.local(object, heap);
    let name: Vec<u16> = key.name().encode_utf16().collect();
    let name =
        alloc_flat_string_body_with_roots(heap, &name, &mut |_| {}).expect("fixture shape key");
    let name = scope.local(name, heap);
    let (child, _) = super::shape_interner::ShapeInterner::child_atom_with_roots(
        heap,
        shape(receiver.for_store(heap), heap),
        super::shape_body::ShapeKey::string(name.for_store(heap)),
        key.atom().id(),
        PropertyFlags::data_default(),
        false,
        &mut |_| {},
    )
    .expect("actual child shape");
    let child = scope.local(child, heap);
    super::capture_store_property_transition_with_shape(
        &mut object,
        heap,
        key,
        &mut value,
        child.for_store(heap),
    )
    .expect("shaped append preparation")
    .expect("actual ordinary shaped append");
    assert_eq!(
        receiver.for_store(heap),
        object,
        "old receiver is stationary"
    );
    assert!(!super::is_dictionary(object, heap));
    assert_eq!(super::get_own(object, heap, key.name()), Some(value));
}

#[test]
fn final_delete_retires_old_load_proof_and_restores_valid_parent_identity() {
    let mut heap = super::fixture_heap();
    let mut object = super::alloc_object_old_for_fixture(&mut heap).expect("old receiver");
    let parent = shape(object, &heap);
    let key = super::intern_fixture_key(&mut heap, "x");
    append_shaped_data_for_fixture(object, &mut heap, key, Value::boolean(true));
    let resolved =
        crate::cache_ir::resolve_atom_data_slot(object, &heap, key).expect("old own proof");
    let old =
        crate::property_ic::PropertyIcSlot::new(crate::property_ic::PropertyIcKind::Load, None);
    old.install(
        crate::property_ic::IcHandler::load_resolved(shape(object, &heap), &resolved)
            .expect("own handler"),
        None,
    );
    assert_eq!(old.probe_load(object, &heap), Some(Value::boolean(true)));
    assert!(super::delete(&mut object, &mut heap, "x").expect("actual final delete"));
    assert_eq!(shape(object, &heap), parent);
    assert!(!super::is_dictionary(object, &heap));
    assert_eq!(old.probe_load(object, &heap), None);
    assert_eq!(super::get_own(object, &heap, "x"), None);
    append_shaped_data_for_fixture(object, &mut heap, key, Value::boolean(false));
    let current =
        crate::cache_ir::resolve_atom_data_slot(object, &heap, key).expect("new actual proof");
    let fresh =
        crate::property_ic::PropertyIcSlot::new(crate::property_ic::PropertyIcKind::Load, None);
    fresh.install(
        crate::property_ic::IcHandler::load_resolved(shape(object, &heap), &current)
            .expect("own handler"),
        None,
    );
    assert_eq!(fresh.probe_load(object, &heap), Some(Value::boolean(false)));
}
