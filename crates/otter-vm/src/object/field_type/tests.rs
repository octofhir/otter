//! Field-summary publication through births, mutations and relocation.
//!
//! # Contents
//! - Exact Int32 values irreversibly widen into canonical packed unions.
//! - Low-byte comparisons identify unchanged words within monotone histories.
//! - Exact shape membership agrees with joining the full field summary.
//! - Defining shapes share summaries across append descendants.
//! - Independent lineages and native scoped writes observe live values.
//!
//! # Invariants
//! - Allocating fixtures keep every object and shape in a handle scope.
//! - Relocation checks compare actual rewritten offsets and retained identities.
//! - No interior field address survives allocation or collection.
//!
//! # See also
//! - `super` owns the packed contract.
//! - `crate::runtime_stubs::FIELD_TYPE_OBSERVE` owns the native observer.

use super::*;
use crate::heap_read::RootCurrent as _;
use crate::object::{self, PropertyFlags, ShapeState};
use crate::property_atom::AtomId;
use crate::string::alloc_flat_string_body_with_roots;
use otter_gc::raw::LocalTransfer as _;
use otter_gc::{EmptyRoots, GcHeap, HandleScope};

fn capacity_root(heap: &mut GcHeap, capacity: usize) -> ShapeHandle {
    let previous = shape_body::null_root(heap);
    let root = shape_body::alloc_root_shape_body_with_roots(
        heap,
        shape_body::ShapePrototype::Null,
        capacity,
        previous,
        ShapeState::ORDINARY,
        &mut |_| {},
    )
    .expect("capacity root");
    shape_body::set_null_root(heap, root);
    root
}

fn child(parent: ShapeHandle, heap: &mut GcHeap, index: u32, accessor: bool) -> ShapeHandle {
    let scope = HandleScope::new(heap.handle_stack());
    let parent = scope.local(parent, heap);
    let key: Vec<u16> = format!("field{index}").encode_utf16().collect();
    let key = alloc_flat_string_body_with_roots(heap, &key, &mut |_| {}).expect("key");
    let key = scope.local(key, heap);
    shape_body::alloc_child_shape_body_with_roots(
        heap,
        &parent,
        shape_body::ShapeKey::string(key.for_store(heap)),
        AtomId::from_global(index + 1000),
        PropertyFlags::data_default(),
        accessor,
        &mut |_| {},
    )
    .expect("child shape")
}

fn sample(shape: ShapeHandle) -> u64 {
    shape_id_sample(shape_body::id_of(shape).raw())
}

#[test]
fn repeated_shape_checks_match_union_widening() {
    let first = shape_id_sample(1);
    let last = shape_id_sample(SHAPE_MASK);
    for old in [
        0,
        NULL,
        int32_sample(1),
        int32_sample(-1),
        boolean_sample(true),
        first,
        last | DOUBLE,
        merge(first, last) | SCALAR_BITS,
    ] {
        for shape in [first, shape_id_sample(2), last] {
            assert_eq!(contains_shape(old, shape), merge(old, shape) == old);
        }
    }
}

#[test]
fn packed_unions_are_canonical_and_saturate() {
    let first = shape_id_sample(7);
    let second = shape_id_sample(3);
    let expected = NULL
        | UNDEFINED
        | (2 << SHAPE_COUNT_SHIFT)
        | (3 << FIRST_SHAPE_SHIFT)
        | (7 << SECOND_SHAPE_SHIFT);
    assert_eq!(merge(first | NULL, second | UNDEFINED), expected);
    assert_eq!(merge(second | UNDEFINED, first | NULL), expected);
    assert_eq!(merge(expected, first), expected);
    assert_eq!(merge(expected, shape_id_sample(11)), TOP);
    assert_eq!(shape_id_sample(0), TOP);
    assert_eq!(shape_id_sample(SHAPE_MASK + 1), TOP);
    assert_eq!(
        shape_id_sample(SHAPE_MASK),
        (1 << SHAPE_COUNT_SHIFT) | (SHAPE_MASK << FIRST_SHAPE_SHIFT)
    );
    assert_eq!(merge(expected, TOP), TOP);
    assert_eq!(merge(TOP, 0), TOP);
    assert_eq!(merge(NULL, 1 << 5), TOP);
    assert_eq!(merge(expected, INT32), expected | INT32);
    assert_eq!(
        merge(INT32 | NULL, INT32 | UNDEFINED),
        INT32 | NULL | UNDEFINED
    );
    assert!(is_canonical(expected));
}

#[test]
fn malformed_counts_and_identity_order_saturate() {
    let one = 1 << SHAPE_COUNT_SHIFT;
    let two = 2 << SHAPE_COUNT_SHIFT;
    for malformed in [
        one,
        3 << FIRST_SHAPE_SHIFT,
        two | (3 << FIRST_SHAPE_SHIFT),
        two | (3 << SECOND_SHAPE_SHIFT),
        SHAPE_COUNT_MASK | (3 << FIRST_SHAPE_SHIFT) | (7 << SECOND_SHAPE_SHIFT),
        two | (7 << FIRST_SHAPE_SHIFT) | (3 << SECOND_SHAPE_SHIFT),
        two | (3 << FIRST_SHAPE_SHIFT) | (3 << SECOND_SHAPE_SHIFT),
        TOP | NULL,
        1 << 5,
        CONST_PAYLOAD | NULL,
        int32_sample(3) | NULL,
        int32_sample(3) | (1 << 40),
    ] {
        assert!(!is_canonical(malformed));
        assert_eq!(merge(malformed, NULL), TOP);
        assert_eq!(merge(UNDEFINED, malformed), TOP);
    }
    for canonical in [
        0,
        NULL,
        UNDEFINED,
        NULL | UNDEFINED,
        INT32,
        INT32 | NULL | UNDEFINED,
        int32_sample(0),
        int32_sample(i32::MIN),
        int32_sample(i32::MAX),
        shape_id_sample(3),
        TOP,
    ] {
        assert!(is_canonical(canonical));
    }
}

#[test]
fn low_byte_equality_identifies_the_full_word_within_one_history() {
    let samples = [
        0,
        NULL,
        UNDEFINED,
        INT32,
        int32_sample(0),
        boolean_sample(false),
        boolean_sample(true),
        int32_sample(-7),
        int32_sample(i32::MIN),
        int32_sample(i32::MAX),
        shape_id_sample(7),
        shape_id_sample(3),
        shape_id_sample(11),
        TOP,
    ];
    let mut states = vec![0];
    let mut cursor = 0;
    while cursor < states.len() {
        let state = states[cursor];
        cursor += 1;
        for sample in samples {
            let next = merge(state, sample);
            assert!(is_canonical(next));
            if !states.contains(&next) {
                states.push(next);
            }
        }
    }
    assert_eq!(states.len(), 63);
    for captured in states {
        let mut history = vec![captured];
        let mut cursor = 0;
        while cursor < history.len() {
            let state = history[cursor];
            cursor += 1;
            for sample in samples {
                let next = merge(state, sample);
                if next as u8 == captured as u8 {
                    assert_eq!(
                        next, captured,
                        "a low-byte guard preserves exact identities"
                    );
                }
                if !history.contains(&next) {
                    history.push(next);
                }
            }
        }
    }
}

#[test]
fn constant_int32_values_widen_once_without_confusing_shape_payloads() {
    for value in [0, 7, -7, i32::MIN, i32::MAX] {
        let exact = int32_sample(value);
        assert!(is_canonical(exact));
        assert_eq!(int32_constant(exact), Some(value));
        assert!(is_int32_only(exact));
        assert_eq!(merge(0, exact), exact);
        assert_eq!(merge(exact, exact), exact);
        assert_eq!(merge(exact, int32_sample(value.wrapping_add(1))), INT32);
        assert_eq!(merge(INT32, exact), INT32);
        assert_eq!(merge(exact, NULL), INT32 | NULL);
        assert_eq!(merge(UNDEFINED, exact), INT32 | UNDEFINED);
        assert_eq!(merge(exact, shape_id_sample(7)), INT32 | shape_id_sample(7));
        assert_eq!(merge(shape_id_sample(7), exact), INT32 | shape_id_sample(7));
        assert_ne!(exact as u8, INT32 as u8);
    }
    assert_eq!(int32_constant(INT32), None);
    assert_eq!(int32_constant(shape_id_sample(7)), None);
    assert!(!is_int32_only(INT32 | NULL));
}

#[test]
fn append_descendants_share_only_defining_data_cells() {
    let mut heap = object::fixture_heap();
    let scope = HandleScope::new(heap.handle_stack());
    let root = scope.local(object::fixture_root_shape(&mut heap).unwrap(), &heap);
    let first = scope.local(child(root.for_store(&heap), &mut heap, 0, false), &heap);
    let second = scope.local(child(first.for_store(&heap), &mut heap, 1, false), &heap);
    let accessor = scope.local(child(second.for_store(&heap), &mut heap, 2, true), &heap);
    assert_eq!(
        owner(&heap, second.for_store(&heap), 0),
        Some(first.for_store(&heap))
    );
    assert_eq!(
        owner(&heap, accessor.for_store(&heap), 1),
        Some(second.for_store(&heap))
    );
    assert_eq!(owner(&heap, accessor.for_store(&heap), 2), None);
    assert_eq!(owner(&heap, accessor.for_store(&heap), 3), None);
    assert_eq!(owner(&heap, root.for_store(&heap), 0), None);
    assert_eq!(
        owner(&heap, shape_body::dictionary_of(root.for_store(&heap)), 0),
        None
    );
    assert_eq!(owner(&heap, ShapeHandle::null(), 0), None);
    observe_owner(&heap, first.for_store(&heap), Value::NULL);
    observe_owner(&heap, first.for_store(&heap), Value::UNDEFINED);
    assert_eq!(
        snapshot(owner(&heap, second.for_store(&heap), 0).unwrap()),
        NULL | UNDEFINED
    );
    assert_eq!(
        observer_owner(&heap, second.for_store(&heap), 0),
        Some(first.for_store(&heap))
    );
    observe_owner(&heap, first.for_store(&heap), Value::number_i32(3));
    assert_eq!(snapshot(first.for_store(&heap)), INT32 | NULL | UNDEFINED);
    assert_eq!(
        observer_owner(&heap, second.for_store(&heap), 0),
        Some(first.for_store(&heap))
    );
    observe_owner(&heap, first.for_store(&heap), Value::number_f64(3.5));
    assert_eq!(
        snapshot(first.for_store(&heap)),
        INT32 | DOUBLE | NULL | UNDEFINED
    );
    assert_eq!(
        observer_owner(&heap, second.for_store(&heap), 0),
        Some(first.for_store(&heap))
    );
    observe_owner(&heap, first.for_store(&heap), Value::TRUE);
    assert_eq!(snapshot(first.for_store(&heap)), TOP);
    assert_eq!(
        observer_owner(&heap, second.for_store(&heap), 0),
        Some(ShapeHandle::null())
    );
    assert_eq!(observer_owner(&heap, second.for_store(&heap), 99), None);
}

#[test]
fn shaped_births_observe_inline_suffix_and_live_undefined() {
    for capacity in [0, 4] {
        let mut heap = object::fixture_heap();
        heap.set_gc_stress(0, false);
        let scope = HandleScope::new(heap.handle_stack());
        let root = scope.local(capacity_root(&mut heap, capacity), &heap);
        let root_shape = root.for_store(&heap);
        let target = scope.local(
            object::alloc_object_with_roots(&mut heap, root_shape, &mut |_| {}).expect("target"),
            &heap,
        );
        let mut layout = root.clone();
        let count = capacity + 2;
        for index in 0..count {
            layout = scope.local(
                child(layout.for_store(&heap), &mut heap, index as u32, false),
                &heap,
            );
        }
        let mut values = vec![Value::object(target.for_store(&heap)); count];
        let layout_shape = layout.for_store(&heap);
        let object = scope.local(
            object::alloc_object_with_shape_and_values_roots(
                &mut heap,
                layout_shape,
                &mut values,
                otter_gc::SitePlacement::Young(0),
                &mut |_| {},
            )
            .expect("complete shaped birth"),
            &heap,
        );
        for (index, value) in values.iter().enumerate() {
            assert_eq!(
                snapshot(owner(&heap, layout.for_store(&heap), index as u32).unwrap()),
                sample(root.for_store(&heap))
            );
            assert_eq!(
                object::layout_slot(object.for_store(&heap), &heap, index),
                *value
            );
        }
        // A newly born receiver has no prior shape and no observed values.
        // Force collection between suffix and body admission.
        let root_shape = root.for_store(&heap);
        let layout_shape = layout.for_store(&heap);
        assert!(shape_body::is_stable(root_shape));
        heap.set_gc_stress(1, true);
        let pending = scope.local(
            object::alloc_constructor_receiver(
                &mut heap,
                root_shape,
                Some(layout_shape),
                count + 3,
            )
            .expect("pending receiver"),
            &heap,
        );
        assert!(shape_body::is_stable(root.for_store(&heap)));
        assert_eq!(
            object::shape(pending.for_store(&heap), &heap),
            layout.for_store(&heap)
        );
        assert_eq!(
            pending.read(&heap, object::ObjectBody::slab_capacity),
            count + 3
        );
        let root_shape = root.for_store(&heap);
        let ordinary = scope.local(
            object::alloc_constructor_receiver(&mut heap, root_shape, None, count)
                .expect("reserved root"),
            &heap,
        );
        assert_eq!(
            object::shape(ordinary.for_store(&heap), &heap),
            root.for_store(&heap)
        );
        assert_eq!(
            ordinary.read(&heap, object::ObjectBody::slab_capacity),
            count
        );
        heap.set_gc_stress(0, false);
        for index in 0..count {
            assert_eq!(
                snapshot(owner(&heap, layout.for_store(&heap), index as u32).unwrap()),
                sample(root.for_store(&heap))
            );
            assert!(object::layout_slot(pending.for_store(&heap), &heap, index).is_undefined());
        }
        let layout_shape = layout.for_store(&heap);
        let _undefined = scope.local(
            object::alloc_object_with_shape_roots(&mut heap, layout_shape, &mut |_| {})
                .expect("undefined shaped birth"),
            &heap,
        );
        for index in 0..count {
            assert_eq!(
                snapshot(owner(&heap, layout.for_store(&heap), index as u32).unwrap()),
                sample(root.for_store(&heap)) | UNDEFINED
            );
        }
    }
}

#[test]
fn publication_observes_self_references_after_the_shape_changes() {
    let mut heap = object::fixture_heap();
    let scope = HandleScope::new(heap.handle_stack());
    let receiver = scope.local(
        object::alloc_fixture_object_with_roots(&mut heap, &mut |_| {}).unwrap(),
        &heap,
    );
    let source = object::shape(receiver.for_store(&heap), &heap);
    let first = scope.local(child(source, &mut heap, 0, false), &heap);
    let self_reference = Value::from_local(&heap, &receiver);
    object::descriptor_install::append_shaped(&receiver, &mut heap, &first, 0, self_reference);
    heap.collect_minor(EmptyRoots)
        .expect("relocate self-reference");
    assert_eq!(
        object::layout_slot(receiver.for_store(&heap), &heap, 0),
        Value::from_local(&heap, &receiver)
    );
    assert_eq!(
        snapshot(first.for_store(&heap)),
        sample(first.for_store(&heap))
    );
    assert!(!shape_body::is_stable(source));
    let first_shape = first.for_store(&heap);
    let changed = scope.local(
        object::state_transition::prepare_state_shape(
            &mut heap,
            first_shape,
            ShapeState::ORDINARY.with_extensible(false),
            &mut |_| {},
        )
        .expect("independent state lineage"),
        &heap,
    );
    assert_eq!(
        snapshot(owner(&heap, changed.for_store(&heap), 0).unwrap()),
        0
    );
    let changed_shape = changed.for_store(&heap);
    object::state_transition::install_state_shape(
        receiver.for_store(&heap),
        &mut heap,
        changed_shape,
    );
    assert_eq!(
        snapshot(owner(&heap, changed.for_store(&heap), 0).unwrap()),
        sample(changed.for_store(&heap))
    );
    assert!(!shape_body::is_stable(first.for_store(&heap)));
    assert!(shape_body::is_stable(changed.for_store(&heap)));
}

#[test]
fn live_stores_widen_two_shapes_and_alias_changes_retire_target_stability() {
    let mut heap = object::fixture_heap();
    let scope = HandleScope::new(heap.handle_stack());
    let source = object::fixture_root_shape(&mut heap).unwrap();
    let field = scope.local(child(source, &mut heap, 0, false), &heap);
    let field_shape = field.for_store(&heap);
    let receiver = scope.local(
        object::alloc_object_with_shape_roots(&mut heap, field_shape, &mut |_| {}).unwrap(),
        &heap,
    );
    let mut shapes = Vec::new();
    let mut targets = Vec::new();
    for capacity in [1, 2, 3] {
        let shape = scope.local(capacity_root(&mut heap, capacity), &heap);
        let shape_shape = shape.for_store(&heap);
        let target = scope.local(
            object::alloc_object_with_roots(&mut heap, shape_shape, &mut |_| {}).unwrap(),
            &heap,
        );
        shapes.push(shape);
        targets.push(target);
    }
    let value = Value::object(targets[0].for_store(&heap));
    object::write_layout_slot(&mut receiver.for_store(&heap), &mut heap, 0, value);
    object::write_layout_slot(&mut receiver.for_store(&heap), &mut heap, 0, Value::NULL);
    let value = Value::object(targets[1].for_store(&heap));
    object::write_layout_slot(&mut receiver.for_store(&heap), &mut heap, 0, value);
    let observed = merge(
        UNDEFINED | NULL | sample(shapes[0].for_store(&heap)),
        sample(shapes[1].for_store(&heap)),
    );
    assert_eq!(snapshot(field.for_store(&heap)), observed);
    let changed = scope.local(
        child(shapes[1].for_store(&heap), &mut heap, 0, false),
        &heap,
    );
    object::descriptor_install::append_shaped(&targets[1], &mut heap, &changed, 0, Value::NULL);
    assert!(!shape_body::is_stable(shapes[1].for_store(&heap)));
    assert_eq!(
        snapshot(field.for_store(&heap)),
        observed,
        "alias mutation does not rewrite history"
    );
    let value = Value::object(targets[2].for_store(&heap));
    object::write_layout_slot(&mut receiver.for_store(&heap), &mut heap, 0, value);
    assert_eq!(snapshot(field.for_store(&heap)), TOP);
    object::write_layout_slot(&mut receiver.for_store(&heap), &mut heap, 0, Value::NULL);
    assert_eq!(
        snapshot(field.for_store(&heap)),
        TOP,
        "widening never narrows"
    );
}

#[test]
fn relocation_rewrites_values_without_rewriting_field_identities() {
    let mut heap = object::fixture_heap();
    heap.set_gc_stress(0, false);
    let scope = HandleScope::new(heap.handle_stack());
    let root = scope.local(object::fixture_root_shape(&mut heap).unwrap(), &heap);
    let layout = scope.local(child(root.for_store(&heap), &mut heap, 0, false), &heap);
    let layout_shape = layout.for_store(&heap);
    let receiver = scope.local(
        object::alloc_object_with_shape_roots(&mut heap, layout_shape, &mut |_| {}).unwrap(),
        &heap,
    );
    let root_shape = root.for_store(&heap);
    let target = scope.local(
        object::alloc_object_with_roots(&mut heap, root_shape, &mut |_| {}).unwrap(),
        &heap,
    );
    let original = target.for_store(&heap).raw().offset();
    let value = Value::object(target.for_store(&heap));
    object::write_layout_slot(&mut receiver.for_store(&heap), &mut heap, 0, value);
    let observed = snapshot(layout.for_store(&heap));
    assert_eq!(observed, UNDEFINED | sample(root.for_store(&heap)));
    heap.collect_minor(EmptyRoots).expect("moving collection");
    let value = object::layout_slot(receiver.for_store(&heap), &heap, 0)
        .as_object()
        .unwrap();
    assert_ne!(value.offset(), original, "actual target move");
    assert_eq!(value, target.for_store(&heap));
    assert_eq!(snapshot(layout.for_store(&heap)), observed);
    heap.collect_full(&mut |_| {}).expect("full tracing");
    assert_eq!(snapshot(layout.for_store(&heap)), observed);
}

#[test]
fn native_observation_rejects_invalid_words_and_widens_without_collection() {
    let mut heap = object::fixture_heap();
    let scope = HandleScope::new(heap.handle_stack());
    let root = object::fixture_root_shape(&mut heap).unwrap();
    let field = scope.local(child(root, &mut heap, 0, false), &heap);
    let bits = Value::NULL.to_abi_bits();
    let miss = crate::native_abi::NativeResultPair::miss();
    let observe_native = crate::runtime_stubs::FIELD_TYPE_OBSERVE.entry;
    assert_eq!(
        observe_native(
            std::ptr::null_mut(),
            field.for_store(&heap).raw().offset() as u64,
            bits
        ),
        miss
    );
    for invalid in [0, 1, u32::MAX as u64 + 1] {
        assert_eq!(observe_native(&mut heap, invalid, bits), miss);
    }
    let cycles = heap.gc_cycle_counts();
    assert_eq!(
        observe_native(
            &mut heap,
            field.for_store(&heap).raw().offset() as u64,
            bits
        ),
        crate::native_abi::NativeResultPair::success(Value::UNDEFINED)
    );
    assert_eq!(snapshot(field.for_store(&heap)), NULL);
    assert_eq!(heap.gc_cycle_counts(), cycles);
}

#[test]
fn native_scoped_slot_writes_widen_the_birth_contract() {
    let mut interp = crate::Interpreter::new().expect("fixture interpreter");
    crate::NativeCtx::with_host_context(
        &mut interp,
        crate::NativeCallInfo::default_call(),
        None,
        |ctx| {
            ctx.scope(|mut scope| {
                let layout = scope.object_layout(&["link"]).expect("native layout");
                let receiver = scope.object_of_layout(layout).expect("receiver");
                let target = scope.object().expect("target");
                let receiver_raw = scope.raw(receiver).as_object().unwrap();
                let field = scope.with_turn_parts(|interp, _| {
                    let heap = interp.gc_heap();
                    owner(heap, object::shape(receiver_raw, heap), 0).unwrap()
                });
                assert_eq!(snapshot(field), UNDEFINED);
                scope
                    .set_slot(receiver, 0, target)
                    .expect("native slot write");
                let target_raw = scope.raw(target).as_object().unwrap();
                let target_shape =
                    scope.with_turn_parts(|interp, _| object::shape(target_raw, interp.gc_heap()));
                assert_eq!(snapshot(field), UNDEFINED | sample(target_shape));
                let null = scope.null();
                scope.set_slot(receiver, 0, null).expect("nullable link");
                assert_eq!(snapshot(field), UNDEFINED | NULL | sample(target_shape));
                let array = scope.array(0).expect("exotic target");
                scope.set_slot(receiver, 0, array).expect("exotic store");
                assert_eq!(snapshot(field), TOP);
                scope
                    .set_slot(receiver, 0, target)
                    .expect("later ordinary store");
                assert_eq!(snapshot(field), TOP);
            });
        },
    );
}

#[test]
fn numeric_words_preserve_int32_constant_and_double_categories() {
    let mut heap = object::fixture_heap();
    let zero = Value::double(0.0);
    assert!(zero.as_i32().is_none());
    assert_eq!(classify(&heap, zero), DOUBLE);
    let exact = classify(&heap, Value::number_i32(0));
    assert_eq!(int32_constant(exact), Some(0));
    assert_eq!(merge(exact, DOUBLE), INT32 | DOUBLE);
    assert!(is_number_only(INT32 | DOUBLE));
    assert!(is_number_only(DOUBLE));
    assert!(!is_int32_only(DOUBLE));
    assert!(!is_number_only(DOUBLE | UNDEFINED));
    let root = object::fixture_root_shape(&mut heap).unwrap();
    let shape = child(root, &mut heap, 0, false);
    observe_owner(&heap, shape, zero);
    assert_eq!(snapshot(shape), DOUBLE);
    observe_owner(&heap, shape, Value::number_i32(0));
    assert_eq!(snapshot(shape), INT32 | DOUBLE);
    observe_owner(&heap, shape, Value::TRUE);
    assert_eq!(snapshot(shape), TOP);
}

#[test]
fn numeric_birth_rewrites_disjoint_inline_and_overflow_input_roots() {
    struct Reclaimable([u64; 16384]);
    impl otter_gc::SafeTraceable for Reclaimable {
        const TYPE_TAG: u8 = 0xe8;
        fn trace_slots_safe(&mut self, _: &mut otter_gc::BodyTracer<'_>) {
            let _ = self.0[0];
        }
    }
    let mut heap = GcHeap::with_max_heap_bytes(4 * 1024 * 1024).unwrap();
    heap.set_gc_stress(0, false);
    object::register_gc_traceables(&mut heap);
    let mut shapes = object::ShapeRuntime::new(&mut heap).unwrap();
    let root = shapes
        .new_root(
            &mut heap,
            shape_body::ShapePrototype::Null,
            1,
            ShapeHandle::null(),
            ShapeState::ORDINARY,
            &mut |_| {},
        )
        .unwrap();
    let mut layout = root;
    for name in ["prefix", "number", "suffix"] {
        layout = shapes
            .child_with_roots(
                &mut heap,
                layout,
                name,
                PropertyFlags::data_default(),
                false,
                &mut |_| {},
            )
            .unwrap();
    }
    let prefix = object::alloc_object_with_roots(&mut heap, root, &mut |_| {}).unwrap();
    let suffix = object::alloc_object_with_roots(&mut heap, root, &mut |_| {}).unwrap();
    let before = [prefix.offset(), suffix.offset()];
    let mut values = [
        Value::object(prefix),
        Value::double(0.0),
        Value::object(suffix),
    ];
    let _ = heap.alloc_old(Reclaimable([0; 16384])).unwrap();
    let reserved = heap.max_heap_bytes() - heap.tracked_bytes();
    heap.reserve_bytes_no_collect(reserved).unwrap();
    let cycles = heap.gc_cycle_counts();
    let result = object::alloc_object_with_shape_and_values_roots(
        &mut heap,
        layout,
        &mut values,
        otter_gc::SitePlacement::Young(0),
        &mut |_| {},
    )
    .unwrap();
    heap.release_bytes(reserved);
    assert!(
        heap.gc_cycle_counts().1 > cycles.1,
        "slab allocation really collected"
    );
    assert_ne!(values[0].as_object().unwrap().offset(), before[0]);
    assert_ne!(values[2].as_object().unwrap().offset(), before[1]);
    assert_eq!(object::layout_slot(result, &heap, 0), values[0]);
    assert_eq!(object::layout_slot(result, &heap, 1), values[1]);
    assert_eq!(object::layout_slot(result, &heap, 2), values[2]);
    assert_eq!(
        snapshot(owner(&heap, layout, 1).unwrap()),
        DOUBLE,
        "raw Double(0) was not changed into an Int32 observation"
    );
}
