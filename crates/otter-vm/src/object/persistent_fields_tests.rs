//! Persistent property banks through copying, relocation and layout changes.
//!
//! # Contents
//! - Grown suffix slabs independently own copied young-child edges.
//! - Parallel scavenges preserve children when the owner and its slab
//!   are independently remembered.
//! - A receiver keeps its physical prefix after constructor slack shrinks.
//! - Capacity 0/4/64 objects preserve values and descriptors across deletion,
//!   prototype replacement, sealing and freezing with rooted fallible owners.
//!
//! # Invariants
//! - Moving-GC assertions inspect rewritten child offsets and payloads.
//! - Object storage is inspected only after an allocation or collection ends.
//! - No interior field address survives an allocating operation.
//!
//! # See also
//! - [`super::field_location`] owns bank-relative geometry.
//! - [`super::reserve_slot_capacity`] publishes initialized suffix storage.

use super::*;
use otter_gc::{EmptyRoots, HandleScope, SafeTraceable};

struct Child {
    marker: u64,
}

impl SafeTraceable for Child {
    const TYPE_TAG: u8 = 0xe8;

    fn trace_slots_safe(&mut self, _visitor: &mut BodyTracer<'_>) {}
}

fn capacity_root(heap: &mut GcHeap, capacity: usize) -> ShapeHandle {
    let head = fixture_root_shape(heap).expect("fixture root");
    if let Some(root) = shape_body::root_for_layout(head, capacity, ShapeState::ORDINARY) {
        return root;
    }
    let root = shape_body::alloc_root_shape_body_with_roots(
        heap,
        shape_body::ShapePrototype::Null,
        capacity,
        head,
        ShapeState::ORDINARY,
        &mut |_| {},
    )
    .expect("capacity root");
    shape_body::set_null_root(heap, root);
    root
}

fn seeded_object(heap: &mut GcHeap, capacity: usize, fields: usize) -> JsObject {
    let root = capacity_root(heap, capacity);
    let mut object = alloc_object_body_old(heap, empty_object_body(root)).expect("old owner");
    for index in 0..fields {
        assert!(
            define_own_property_in_place(
                &mut object,
                heap,
                &format!("p{index}"),
                PropertyDescriptor::data(Value::number_i32(index as i32 + 10), true, true, true)
            )
            .expect("fixture property allocation")
        );
    }
    object
}

#[test]
fn grown_suffix_owns_copied_children_before_publication() {
    for capacity in [0, 4, 64] {
        let mut heap = GcHeap::new().expect("heap");
        // This fixture needs a definitely young child at its explicit minor
        // collection; production stress is exercised by the other proofs.
        heap.set_gc_stress(0, false);
        let scope = HandleScope::new(heap.handle_stack());
        let fields = capacity.max(4) + 5;
        let owner = scope.local(seeded_object(&mut heap, capacity, fields), &heap);
        let old_slab = scope.local(owner.read(&heap, |body| body.slab), &heap);
        let overflow_slot = capacity;
        let original_child;
        {
            let children = HandleScope::new(heap.handle_stack());
            let child = children.local(
                heap.alloc(Child { marker: 317 }).expect("young child"),
                &heap,
            );
            original_child = child.for_store(&heap).raw().offset();
            assert!(child.borrow(&heap).is_young());
            let mut object = owner.for_store(&heap);
            let child_value = Value::from_cell(child.for_store(&heap).raw());
            assert!(
                ordinary_set_data_property(
                    &mut object,
                    &mut heap,
                    &format!("p{overflow_slot}"),
                    child_value
                )
                .expect("fixture assignment allocation")
            );
            let current_capacity = heap.read_payload(object, ObjectBody::slab_capacity);
            reserve_slot_capacity(&mut object, &mut heap, current_capacity + 1, &mut [])
                .expect("suffix growth");
            assert_eq!(object, owner.for_store(&heap));
        }
        let grown = scope.local(owner.read(&heap, |body| body.slab), &heap);
        assert_ne!(grown.for_store(&heap), old_slab.for_store(&heap));
        // A marked, detached slab must have no stale nursery edges after
        // growth. Reattach the cleared slab to inspect it and ensure only
        // the grown slab's own barrier can relocate the copied child.
        owner.store_field(&mut heap, &old_slab, otter_gc::gc_field!(ObjectBody, slab));
        owner.read(&heap, ObjectBody::debug_verify_field_layout);
        assert_eq!(
            get_own(owner.for_store(&heap), &heap, &format!("p{overflow_slot}")),
            Some(Value::undefined()),
            "retired slab must release the nursery edge before the next minor"
        );
        let before = heap.gc_cycle_counts().0;
        heap.collect_minor(EmptyRoots).expect("real child move");
        assert_eq!(heap.gc_cycle_counts().0, before + 1);
        let copied = slot_slab::word(&grown.borrow(&heap), 0);
        let child = copied.as_cell::<Child>().expect("live copied child");
        assert_ne!(child.offset(), original_child, "actual relocation");
        assert_eq!(heap.read_payload(child, |body| body.marker), 317);
        heap.collect_minor(EmptyRoots).expect("second child move");
        heap.collect_full(&mut |_| {}).expect("full slab tracing");
        let copied = slot_slab::word(&grown.borrow(&heap), 0);
        let child = copied
            .as_cell::<Child>()
            .expect("copied child after full GC");
        assert_eq!(heap.read_payload(child, |body| body.marker), 317);
    }
}

#[test]
fn parallel_scavenge_promotes_children_of_remembered_owners_and_grown_slabs() {
    // Two 4 KiB children per owner cross the 1 MiB parallel dispatch
    // threshold. Helpers may join late or never, so check the remembered
    // work and its results independently of thread scheduling.
    const OWNERS: usize = 128;
    struct Payload([u64; 512]);
    impl SafeTraceable for Payload {
        const TYPE_TAG: u8 = 0xe9;

        fn trace_slots_safe(&mut self, _: &mut BodyTracer<'_>) {}
    }

    let mut heap = GcHeap::new().expect("heap");
    heap.set_gc_stress(0, false);
    let scope = HandleScope::new(heap.handle_stack());
    let owners: Vec<_> = (0..OWNERS)
        .map(|_| scope.local(seeded_object(&mut heap, 4, 5), &heap))
        .collect();
    heap.collect_full(&mut |_| {})
        .expect("settle fixture roots");

    for round in 0..2 {
        let before = heap.gc_cycle_counts().0;
        let marker = |i: usize, bank: usize| (round * 2 * OWNERS + bank * OWNERS + i + 1) as u64;
        let mut offsets = vec![[0; 2]; OWNERS];
        // Publish all inline stores first so the owners and their new
        // slabs occupy separate remembered chunks, even after dedup.
        for (bank, index) in [0, 4].into_iter().enumerate() {
            for (i, owner) in owners.iter().enumerate() {
                let child = heap
                    .alloc(Payload([marker(i, bank); 512]))
                    .expect("nursery child");
                offsets[i][bank] = child.offset();
                overwrite_slot(
                    owner.for_store(&heap),
                    &mut heap,
                    index,
                    Value::from_cell(child.raw()),
                );
            }
        }
        for owner in &owners {
            let mut object = owner.for_store(&heap);
            let capacity = owner.read(&heap, ObjectBody::slab_capacity);
            reserve_slot_capacity(&mut object, &mut heap, capacity + 1, &mut [])
                .expect("remember the new slab through its birth trace");
        }
        heap.collect_minor(EmptyRoots).expect("promote both banks");
        assert_eq!(heap.gc_cycle_counts().0, before + 1);
        let stats = heap.stats().last_scavenge;
        assert!(stats.promoted_bytes >= 2 * OWNERS * size_of::<Payload>());
        assert!(stats.dirty_cards_scanned >= 2 * OWNERS);
        // The owner's suffix walk and the slab's own trace may both
        // see the same slot. Both must leave the promoted child there.
        assert!(stats.objects_retraced >= 2 * OWNERS);
        let check = HandleScope::new(heap.handle_stack());
        for (i, owner) in owners.iter().enumerate() {
            for (bank, key) in ["p0", "p4"].into_iter().enumerate() {
                let child = get_own(owner.for_store(&heap), &heap, key)
                    .unwrap()
                    .as_cell::<Payload>()
                    .expect("relocated child");
                assert_ne!(child.offset(), offsets[i][bank]);
                let child = check.local(child, &heap);
                assert!(!child.borrow(&heap).is_young());
                assert_eq!(child.read(&heap, |p| p.0[511]), marker(i, bank));
            }
        }
    }
}

#[test]
fn completed_slack_keeps_the_physical_prefix_separate_from_later_overflow() {
    let mut heap = GcHeap::new().expect("heap");
    heap.set_gc_stress(0, false);
    let scope = HandleScope::new(heap.handle_stack());
    let shapes = ShapeRuntime::new(&mut heap).expect("shapes");
    let root = shapes
        .new_root(
            &mut heap,
            shape_body::ShapePrototype::Null,
            64,
            ShapeHandle::null(),
            ShapeState::ORDINARY.with_provisional(true),
            &mut |_| {},
        )
        .expect("provisional family");
    let owner = scope.local(alloc_object_old(&mut heap, root).expect("receiver"), &heap);
    shapes
        .finish_slack_tracking(&mut heap, root, 1, &mut |_| {})
        .expect("finish family");
    for key in ["prefix", "suffix"] {
        assert!(
            define_own_property_in_place(
                &mut owner.for_store(&heap),
                &mut heap,
                key,
                PropertyDescriptor::data(Value::undefined(), true, true, true),
            )
            .expect("reserve both banks")
        );
    }
    owner.borrow(&heap).read_words(|body, words| {
        assert_eq!(words.len(), 64);
        assert_eq!(body.inline_capacity(), 1);
        assert!(!body.slab.is_null());
    });
    // Neither child was present when the slab was born. The logical
    // suffix starts at slot 1, well within the original 64-word extent.
    let mut offsets = [0; 2];
    for (index, offset) in offsets.iter_mut().enumerate() {
        let child = heap
            .alloc(Child {
                marker: 17 + index as u64,
            })
            .expect("child");
        *offset = child.offset();
        overwrite_slot(
            owner.for_store(&heap),
            &mut heap,
            index,
            Value::from_cell(child.raw()),
        );
    }
    heap.collect_minor(EmptyRoots).expect("move both children");
    for (index, key) in ["prefix", "suffix"].into_iter().enumerate() {
        let child = get_own(owner.for_store(&heap), &heap, key)
            .unwrap()
            .as_cell::<Child>()
            .expect("retained child");
        assert_ne!(child.offset(), offsets[index]);
        assert_eq!(heap.read_payload(child, |c| c.marker), 17 + index as u64);
    }
}

#[test]
fn persistent_banks_rewrite_distinct_children_through_growth_and_delete() {
    for capacity in [0, 4, 64] {
        let mut heap = GcHeap::new().expect("heap");
        heap.set_gc_stress(0, false);
        let scope = HandleScope::new(heap.handle_stack());
        let fields = capacity.max(4) + 2;
        let owner = scope.local(seeded_object(&mut heap, capacity, fields), &heap);
        let suffix_key = format!("p{}", capacity.max(4));
        let initial_offsets;
        {
            let children = HandleScope::new(heap.handle_stack());
            let inline = children.local(
                heap.alloc(Child { marker: 719 }).expect("prefix child"),
                &heap,
            );
            let suffix = children.local(
                heap.alloc(Child { marker: 997 }).expect("suffix child"),
                &heap,
            );
            initial_offsets = [
                inline.for_store(&heap).raw().offset(),
                suffix.for_store(&heap).raw().offset(),
            ];
            let mut object = owner.for_store(&heap);
            let inline_value = Value::from_cell(inline.for_store(&heap).raw());
            assert!(
                ordinary_set_data_property(&mut object, &mut heap, "p0", inline_value)
                    .expect("fixture assignment allocation")
            );
            let suffix_value = Value::from_cell(suffix.for_store(&heap).raw());
            assert!(
                ordinary_set_data_property(&mut object, &mut heap, &suffix_key, suffix_value)
                    .expect("fixture assignment allocation")
            );
        }
        heap.collect_minor(EmptyRoots)
            .expect("move both bank children");
        for ((key, marker), original) in [("p0", 719), (suffix_key.as_str(), 997)]
            .into_iter()
            .zip(initial_offsets)
        {
            let child = get_own(owner.for_store(&heap), &heap, key)
                .unwrap()
                .as_cell::<Child>()
                .expect("moved bank child");
            assert_ne!(child.offset(), original, "actual {key} relocation");
            assert_eq!(heap.read_payload(child, |body| body.marker), marker);
        }
        // The first collection may have promoted those survivors. Replace
        // both fields with new nursery children so the next minor proves
        // relocation through the copied suffix and shifted bank geometry.
        let fresh_offsets;
        {
            let children = HandleScope::new(heap.handle_stack());
            let inline = children.local(
                heap.alloc(Child { marker: 719 }).expect("fresh prefix"),
                &heap,
            );
            let suffix = children.local(
                heap.alloc(Child { marker: 997 }).expect("fresh suffix"),
                &heap,
            );
            for child in [&inline, &suffix] {
                assert!(child.borrow(&heap).is_young());
            }
            fresh_offsets = [
                inline.for_store(&heap).raw().offset(),
                suffix.for_store(&heap).raw().offset(),
            ];
            let mut object = owner.for_store(&heap);
            let inline_value = Value::from_cell(inline.for_store(&heap).raw());
            assert!(
                ordinary_set_data_property(&mut object, &mut heap, "p0", inline_value)
                    .expect("fixture assignment allocation")
            );
            let suffix_value = Value::from_cell(suffix.for_store(&heap).raw());
            assert!(
                ordinary_set_data_property(&mut object, &mut heap, &suffix_key, suffix_value)
                    .expect("fixture assignment allocation")
            );
        }
        let mut object = owner.for_store(&heap);
        let current_capacity = heap.read_payload(object, ObjectBody::slab_capacity);
        reserve_slot_capacity(&mut object, &mut heap, current_capacity + 1, &mut [])
            .expect("copy rewritten suffix");
        assert!(delete(&mut object, &mut heap, "p1").expect("delete fixture"));
        heap.collect_minor(EmptyRoots)
            .expect("move after bank shift");
        for ((key, marker), previous) in [("p0", 719), (suffix_key.as_str(), 997)]
            .into_iter()
            .zip(fresh_offsets)
        {
            let child = get_own(owner.for_store(&heap), &heap, key)
                .unwrap()
                .as_cell::<Child>()
                .expect("shifted bank child");
            assert_ne!(child.offset(), previous, "second actual {key} relocation");
            assert_eq!(heap.read_payload(child, |body| body.marker), marker);
        }
        owner.read(&heap, |body| {
            body.debug_verify_field_layout();
            assert_eq!(body.inline_capacity(), capacity);
        });
    }
}

#[test]
fn dictionary_cross_bank_delete_and_integrity_keep_capacity_and_descriptors() {
    for capacity in [0, 4, 64] {
        let mut heap = GcHeap::new().expect("heap");
        let scope = HandleScope::new(heap.handle_stack());
        let fields = capacity.max(4) + 2;
        let owner = scope.local(seeded_object(&mut heap, capacity, fields), &heap);
        let prototype = scope.local(
            alloc_object_old_for_fixture(&mut heap).expect("prototype"),
            &heap,
        );
        let boundary = capacity.max(1);
        let descriptor_key = format!("p{boundary}");
        assert!(
            define_own_property(
                owner.for_store(&heap),
                &mut heap,
                &descriptor_key,
                PropertyDescriptor::data(Value::number_i32(719), false, false, true),
            )
            .expect("descriptor fixture allocation")
        );
        // Deletion below the boundary shifts the first suffix field into the
        // final inline word when the prefix is nonempty.
        assert!(delete(&mut owner.for_store(&heap), &mut heap, "p0").expect("delete fixture"));
        assert!(is_dictionary(owner.for_store(&heap), &heap));
        let prototype = Value::object(prototype.for_store(&heap));
        assert!(
            set_prototype_value(&mut owner.for_store(&heap), &mut heap, Some(prototype),)
                .expect("set_prototype_value fixture")
        );
        owner.read(&heap, |body| {
            body.debug_verify_field_layout();
            assert_eq!(body.inline_capacity(), capacity);
            if capacity != 0 {
                assert_eq!(
                    body.location_for_slot(capacity - 1),
                    FieldLocation::inline(capacity as u32 - 1)
                );
                assert_eq!(body.slot_word(capacity - 1), Value::number_i32(719));
            }
        });
        let descriptor = get_own_descriptor(owner.for_store(&heap), &heap, &descriptor_key)
            .expect("shifted descriptor");
        assert!(!descriptor.writable());
        assert!(!descriptor.enumerable());
        assert!(descriptor.configurable());
        assert!(
            matches!(descriptor.kind, DescriptorKind::Data { value } if value == Value::number_i32(719))
        );
        assert_eq!(get_own(owner.for_store(&heap), &heap, "p0"), None);
        for index in 1..fields {
            let expected = if index == boundary {
                719
            } else {
                index as i32 + 10
            };
            assert_eq!(
                get_own(owner.for_store(&heap), &heap, &format!("p{index}")),
                Some(Value::number_i32(expected))
            );
        }
        seal(&mut owner.for_store(&heap), &mut heap).expect("seal fixture");
        assert!(
            !delete(&mut owner.for_store(&heap), &mut heap, &descriptor_key)
                .expect("delete fixture")
        );
        freeze(&mut owner.for_store(&heap), &mut heap).expect("freeze fixture");
        assert!(!is_extensible(owner.for_store(&heap), &heap));
        let descriptor = get_own_descriptor(owner.for_store(&heap), &heap, &descriptor_key)
            .expect("frozen descriptor");
        assert!(!descriptor.writable() && !descriptor.enumerable() && !descriptor.configurable());
        heap.collect_full(&mut |_| {})
            .expect("integrity transition GC");
        owner.read(&heap, |body| {
            body.debug_verify_field_layout();
            assert_eq!(body.inline_capacity(), capacity);
        });
        assert_eq!(
            get_own(owner.for_store(&heap), &heap, &descriptor_key),
            Some(Value::number_i32(719))
        );
    }
}
