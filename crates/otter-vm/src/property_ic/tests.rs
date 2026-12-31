use super::{
    IcHandler, IcHandlerKind, InstallOutcome, LoadHit, NamedStore, PropertyIcKind, PropertyIcSlot,
};
use crate::cache_ir::{Lookup, resolve_atom};
use crate::heap_read::CurrentPayload as _;
use crate::heap_read::RootCurrent as _;
use crate::object::{self, PropertyDescriptor};
use crate::property_atom::{AtomId, AtomizedPropertyKey, PropertyAtom};
use crate::{
    Value,
    jit::{JitCacheIrOp, JitKeyAtom, JitKeyedName},
};
use otter_gc::raw::LocalTransfer as _;

fn fresh_heap() -> otter_gc::GcHeap {
    let mut heap = object::fixture_heap();
    for name in ["own", "x", "y", "z", "a", "b", "c", "d", "e"] {
        let _ = object::intern_fixture_key(&mut heap, name);
    }
    heap
}

fn key<'a>(heap: &otter_gc::GcHeap, name: &'a str) -> AtomizedPropertyKey<'a> {
    let atom = crate::isolate_names::names(heap).lookup(name);
    assert!(atom.is_string());
    AtomizedPropertyKey::new(PropertyAtom::new(atom), name)
}

/// Actual shaped append, rather than raw construction's dictionary store.
fn shaped_data_fixture(
    object: object::JsObject,
    heap: &mut otter_gc::GcHeap,
    name: &str,
    value: Value,
) {
    let key = key(heap, name);
    object::append_shaped_data_for_fixture(object, heap, key, value);
}

/// Install the real mapped-arguments lookup producer on an existing old
/// fixture object. Its context is rooted by the production installer while
/// sidecar/state preparation allocates; no raw header latch is fabricated.
fn install_mapped_lookup(obj: &mut object::JsObject, heap: &mut otter_gc::GcHeap) {
    let scope = otter_gc::HandleScope::new(heap.handle_stack());
    let receiver = scope.local(*obj, heap);
    let context = crate::context::alloc_context_with_roots(
        heap,
        crate::context::ContextShape {
            scope_function_id: 0,
            scope_index: 0,
            slot_count: 1,
            has_extension: false,
        },
        Value::undefined(),
        |_| false,
        &mut |_| {},
    )
    .expect("mapped parameter context");
    assert!(crate::context::write_slot(
        heap,
        context,
        0,
        Value::boolean(true)
    ));
    receiver.store_into(heap, obj);
    object::install_mapped_arguments(
        obj,
        heap,
        object::MappedArguments {
            context: scope.local(context, heap),
            entries: smallvec::smallvec![object::MappedArgumentEntry { index: 7, slot: 0 }],
        },
    )
    .expect("actual mapped lookup installation");
    assert!(object::state(*obj, heap).is_opaque());
}

fn own_load_handler(obj: object::JsObject, heap: &otter_gc::GcHeap, name: &str) -> IcHandler {
    let resolved =
        crate::cache_ir::resolve_atom_data_slot(obj, heap, key(heap, name)).expect("own data");
    IcHandler::load_resolved(object::keyed_shape(obj, heap), &resolved).expect("own handler")
}

#[test]
fn cached_store_observes_the_defining_shape_and_misses_after_append() {
    use object::field_type;
    let mut heap = fresh_heap();
    let scope = otter_gc::HandleScope::new(heap.handle_stack());
    let obj = object::alloc_object_old_for_fixture(&mut heap).unwrap();
    let _root = scope.local(obj, &heap);
    shaped_data_fixture(obj, &mut heap, "x", Value::number_i32(1));
    let defining = object::shape(obj, &heap);
    shaped_data_fixture(obj, &mut heap, "y", Value::null());
    let receiver = object::shape(obj, &heap);
    let handler = IcHandler::store_existing(obj, &heap, key(&heap, "x")).unwrap();
    assert_eq!(handler.owner, defining);
    assert_ne!(defining, receiver);
    let slot = PropertyIcSlot::new(PropertyIcKind::Store, None);
    assert_eq!(slot.install(handler, None), InstallOutcome::Installed);
    let other = field_type::snapshot(receiver);
    let mut summary = field_type::snapshot(defining);
    for (value, sample) in [
        (Value::double(1.5), field_type::DOUBLE),
        (
            Value::object(obj),
            field_type::shape_id_sample(object::shape_body::id_of(receiver).raw()),
        ),
    ] {
        assert!(matches!(
            slot.probe_store(obj, &mut heap, value),
            NamedStore::Complete
        ));
        assert_eq!(object::get_own(obj, &heap, "x"), Some(value));
        summary = field_type::merge(summary, sample);
        assert_eq!(field_type::snapshot(defining), summary);
        assert_eq!(field_type::snapshot(receiver), other);
    }
    shaped_data_fixture(obj, &mut heap, "z", Value::null());
    assert!(matches!(
        slot.probe_store(obj, &mut heap, Value::null()),
        NamedStore::Miss
    ));
    assert_eq!(object::get_own(obj, &heap, "x"), Some(Value::object(obj)));
    assert_eq!(field_type::snapshot(defining), summary);
}

#[test]
fn numeric_cache_words_preserve_values_with_an_absorbing_top_owner() {
    use object::field_type;
    let mut vm = crate::Interpreter::new().expect("fixture interpreter");
    vm.with_handle_scope(|vm, scope| {
        let mut receiver = object::alloc_object_old_for_fixture(&mut vm.gc_heap).unwrap();
        let rooted = vm.scoped_value(scope, Value::object(receiver));
        vm.create_data_property(&mut receiver, "numericWord", Value::number_i32(0))
            .unwrap();
        let shape = object::shape(receiver, &vm.gc_heap);
        let owner = field_type::owner(&vm.gc_heap, shape, 0).unwrap();
        field_type::set_snapshot_for_test(owner, field_type::TOP);
        let atom = crate::isolate_names::names(&vm.gc_heap).lookup("numericWord");
        let property = AtomizedPropertyKey::new(PropertyAtom::new(atom), "numericWord");
        let proof = super::OwnFieldStore::resolve(receiver, &vm.gc_heap, property).unwrap();
        assert!(proof.owner.is_null(), "Top skips observation only");
        let store = PropertyIcSlot::new(PropertyIcKind::Store, None);
        vm.cached_roots().property_cache.record_own_store(&proof);
        store.install(proof.into_handler(), None);
        let load = PropertyIcSlot::new(PropertyIcKind::Load, None);
        let resolved =
            crate::cache_ir::resolve_atom_data_slot(receiver, &vm.gc_heap, property).unwrap();
        load.install(IcHandler::load_resolved(shape, &resolved).unwrap(), None);
        for physical in [
            Value::double(0.0),
            Value::double(-0.0),
            Value::double(1.25),
            Value::TRUE,
            Value::UNDEFINED,
        ] {
            assert!(matches!(
                store.probe_store(receiver, &mut vm.gc_heap, physical),
                NamedStore::Complete
            ));
            assert_eq!(load.probe_load(receiver, &vm.gc_heap), Some(physical));
            assert_eq!(object::shape(receiver, &vm.gc_heap), shape);
            assert!(
                crate::property_cache::PropertyActionCache::replay_store(
                    receiver,
                    &mut vm.gc_heap,
                    property,
                    &physical
                )
                .unwrap()
                .is_some()
            );
            assert_eq!(
                object::get_own(receiver, &vm.gc_heap, "numericWord"),
                Some(physical)
            );
        }
        assert_eq!(vm.escape_scoped(rooted).as_object(), Some(receiver));
        assert_eq!(field_type::snapshot(owner), field_type::TOP);
    });
}

#[test]
fn cached_append_only_commits_before_publication_when_the_child_fits() {
    for inline in [0, 2] {
        let mut heap = otter_gc::GcHeap::new().unwrap();
        heap.set_gc_stress(0, false);
        object::register_gc_traceables(&mut heap);
        let mut shapes = object::ShapeRuntime::new(&mut heap).unwrap();
        let scope = otter_gc::HandleScope::new(heap.handle_stack());
        let root = shapes
            .new_root(
                &mut heap,
                object::shape_body::ShapePrototype::Null,
                inline,
                object::ShapeHandle::null(),
                object::ShapeState::ORDINARY,
                &mut |_| {},
            )
            .unwrap();
        let root = scope.local(root, &heap);
        let source = root.for_store(&heap);
        let child = shapes
            .child_with_roots(
                &mut heap,
                source,
                "cached",
                object::PropertyFlags::data_default(),
                false,
                &mut |_| {},
            )
            .unwrap();
        let child = scope.local(child, &heap);
        let property = key(&heap, "cached");
        let other = object::intern_fixture_key(&mut heap, "other");
        let source = root.for_store(&heap);
        let mut sample =
            object::alloc_object_with_shape_roots(&mut heap, source, &mut |_| {}).unwrap();
        let shape = child.for_store(&heap);
        let mut v = Value::TRUE;
        let transition = object::capture_store_property_transition_with_shape(
            &mut sample,
            &mut heap,
            property,
            &mut v,
            shape,
        )
        .unwrap()
        .unwrap();
        let slot = PropertyIcSlot::new(PropertyIcKind::Store, None);
        let parent = root.for_store(&heap);
        slot.install(
            IcHandler::store_transition(&heap, parent, &transition).unwrap(),
            None,
        );
        let receiver =
            object::alloc_object_with_shape_roots(&mut heap, parent, &mut |_| {}).unwrap();
        let receiver = scope.local(receiver, &heap);
        let obj = receiver.for_store(&heap);
        let before = heap.gc_cycle_counts();
        assert_eq!(
            transition
                .commit(obj, &mut heap, other, Value::FALSE)
                .unwrap(),
            None
        );
        let hit = slot.probe_store(obj, &mut heap, Value::object(obj));
        assert_eq!(before, heap.gc_cycle_counts());
        if inline == 0 {
            assert!(matches!(hit, NamedStore::Transition(_)));
            assert_eq!(object::shape(obj, &heap), parent);
            assert_eq!(object::get_own(obj, &heap, "cached"), None);
            assert_eq!(slot.stats().store_hits, 0);
            assert!(
                hit.finish(obj, &mut heap, property, Value::object(obj))
                    .unwrap()
            );
        } else {
            assert!(matches!(hit, NamedStore::Complete));
        }
        let obj = receiver.for_store(&heap);
        assert_eq!(object::shape(obj, &heap), child.for_store(&heap));
        assert_eq!(
            object::get_own(obj, &heap, "cached"),
            Some(Value::object(obj))
        );
        assert_eq!(slot.stats().store_hits, 1);
    }
}

#[test]
fn numeric_capture_updates_moving_receiver_and_incoming_on_overflow() {
    struct Reclaimable([u64; 16384]);
    impl otter_gc::SafeTraceable for Reclaimable {
        const TYPE_TAG: u8 = 0xe8;
        fn trace_slots_safe(&mut self, _: &mut otter_gc::BodyTracer<'_>) {
            let _ = self.0[0];
        }
    }
    let mut heap = otter_gc::GcHeap::with_max_heap_bytes(4 * 1024 * 1024).expect("capped heap");
    heap.set_gc_stress(0, false);
    object::register_gc_traceables(&mut heap);
    let mut shapes = object::ShapeRuntime::new(&mut heap).expect("shape owner");
    let root = shapes
        .new_root(
            &mut heap,
            object::shape_body::ShapePrototype::Null,
            0,
            object::ShapeHandle::null(),
            object::ShapeState::ORDINARY,
            &mut |_| {},
        )
        .expect("zero-inline-capacity root");
    let child = shapes
        .child_with_roots(
            &mut heap,
            root,
            "movingCapture",
            object::PropertyFlags::data_default(),
            false,
            &mut |_| {},
        )
        .expect("prebuilt append child");
    let atom = crate::isolate_names::names(&heap).lookup("movingCapture");
    let property = AtomizedPropertyKey::new(PropertyAtom::new(atom), "movingCapture");
    let mut receiver = object::alloc_object_with_shape_roots(&mut heap, root, &mut |_| {})
        .expect("young receiver");
    let incoming = object::alloc_object_with_shape_roots(&mut heap, root, &mut |_| {})
        .expect("young incoming object");
    let mut value = Value::object(incoming);
    // The cap forces the first overflow slab's old allocation to full-collect.
    // No frame/provider or handle arena owns either object: only the capture
    // API's actual mutable operand slots can preserve and rewrite them.
    let _ = heap
        .alloc_old(Reclaimable([0; 16384]))
        .expect("reclaimable slab budget");
    let reserved = heap.max_heap_bytes() - heap.tracked_bytes();
    heap.reserve_bytes_no_collect(reserved)
        .expect("fill cap without collection");
    let receiver_before = receiver.offset();
    let incoming_before = incoming.offset();
    let cycles_before = heap.gc_cycle_counts();
    let transition = object::capture_store_property_transition_with_shape(
        &mut receiver,
        &mut heap,
        property,
        &mut value,
        child,
    )
    .expect("collecting append preparation")
    .expect("ordinary own append");
    heap.release_bytes(reserved);
    assert!(heap.gc_cycle_counts().1 > cycles_before.1);
    assert_ne!(
        receiver.offset(),
        receiver_before,
        "receiver actually moved"
    );
    assert_ne!(
        value.as_object().unwrap().offset(),
        incoming_before,
        "incoming object actually moved"
    );
    assert_eq!(object::shape(receiver, &heap), transition.target.shape());
    assert!(!object::field_location_at(receiver, &heap, 0).is_inline());
    assert_eq!(
        object::get_own(receiver, &heap, property.name()),
        Some(value)
    );
}

/// `count` objects with pairwise distinct shapes, each owning `x`.
fn distinct_receivers(heap: &mut otter_gc::GcHeap, count: usize) -> Vec<object::JsObject> {
    const PREFIX: [&str; 12] = ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l"];
    for name in &PREFIX[..count] {
        object::intern_fixture_key(heap, name);
    }
    (0..count)
        .map(|index| {
            let obj = object::alloc_object_old_for_fixture(heap).unwrap();
            shaped_data_fixture(obj, heap, PREFIX[index], Value::null());
            shaped_data_fixture(obj, heap, "x", Value::number_i32(index as i32));
            obj
        })
        .collect()
}

#[test]
fn attempted_uncacheable_site_is_distinct_from_cold_and_can_later_attach() {
    let mut heap = fresh_heap();
    let slot = PropertyIcSlot::new(PropertyIcKind::Load, None);
    assert!(!slot.attempted());
    assert!(slot.record_attempt());
    assert!(slot.attempted());
    assert_eq!(slot.entry_count(), 0);
    assert!(!slot.record_attempt());

    let obj = object::alloc_object_old_for_fixture(&mut heap).unwrap();
    shaped_data_fixture(obj, &mut heap, "x", Value::boolean(true));
    assert_eq!(
        slot.install(own_load_handler(obj, &heap, "x"), None),
        InstallOutcome::Installed
    );
    assert_eq!(slot.entry_count(), 1);
    assert!(slot.attempted());
    assert_eq!(slot.probe_load(obj, &heap), Some(Value::boolean(true)));
}

#[test]
fn slot_grows_until_capacity_then_becomes_terminally_megamorphic() {
    let mut heap = fresh_heap();
    let receivers = distinct_receivers(&mut heap, 5);
    let slot = PropertyIcSlot::new(PropertyIcKind::Load, None);
    for (index, obj) in receivers.iter().take(4).enumerate() {
        assert_eq!(
            slot.install(own_load_handler(*obj, &heap, "x"), None),
            InstallOutcome::Installed
        );
        assert_eq!(slot.entry_count(), index + 1);
    }
    for (index, obj) in receivers.iter().take(4).enumerate() {
        assert_eq!(
            slot.probe_load(*obj, &heap),
            Some(Value::number_i32(index as i32))
        );
    }
    assert_eq!(
        slot.install(own_load_handler(receivers[4], &heap, "x"), None),
        InstallOutcome::BecameMegamorphic
    );
    assert!(slot.is_megamorphic());
    assert_eq!(slot.entry_count(), 0);
    assert_eq!(slot.probe_load(receivers[0], &heap), None);
    assert_eq!(
        slot.install(own_load_handler(receivers[0], &heap, "x"), None),
        InstallOutcome::Unchanged
    );
    assert_eq!(slot.stats().load_installs, 4);
    assert_eq!(slot.stats().load_disables, 1);
}

#[test]
fn overflow_and_site_cache_charge_only_retained_storage() {
    use otter_resource::{ResourceAccount, ResourceClass, ResourceLimits};

    let mut heap = fresh_heap();
    let receivers = distinct_receivers(&mut heap, 5);
    let class = ResourceClass::SourceModuleBytes;
    let overflow = (super::tables::Tables::HEADER
        + std::mem::size_of::<super::CacheAllocation<super::OverflowEntries>>())
        as u64;
    let cache = std::mem::size_of::<super::CacheAllocation<super::SiteLoadCache>>() as u64;
    let account = ResourceAccount::new(
        ResourceLimits::builder()
            .limit(class, overflow + cache)
            .build(),
    );
    let slot = PropertyIcSlot::new(PropertyIcKind::Load, None);
    assert_eq!(std::mem::size_of_val(&slot), 112);
    for (index, receiver) in receivers.iter().enumerate() {
        slot.install(own_load_handler(*receiver, &heap, "x"), Some(&account));
        let expected = match index {
            0 => 0,
            4 => overflow + cache,
            _ => overflow,
        };
        assert_eq!(slot.side_bytes(), expected);
        assert_eq!(account.snapshot().get(class).current(), expected);
    }
    assert!(slot.is_megamorphic());
    drop(slot);
    assert_eq!(account.snapshot().get(class).current(), 0);
}

#[test]
fn a_terminal_cache_without_overflow_pays_for_its_exact_table_and_owner_once() {
    use otter_resource::{ResourceAccount, ResourceClass, ResourceLimits};
    let class = ResourceClass::SourceModuleBytes;
    for (kind, bytes) in [
        (
            PropertyIcKind::Load,
            size_of::<super::CacheAllocation<super::SiteLoadCache>>(),
        ),
        (
            PropertyIcKind::Store,
            size_of::<super::CacheAllocation<super::SiteStoreCache>>(),
        ),
    ] {
        let total = (bytes + super::tables::Tables::HEADER) as u64;
        for limit in [total - 1, total] {
            let account =
                ResourceAccount::new(ResourceLimits::builder().limit(class, limit).build());
            let slot = PropertyIcSlot::new(kind, None);
            slot.begin_write();
            slot.finish_megamorphic(Some(&account), false);
            slot.allocate_site_cache(Some(&account));
            let admitted = limit == total;
            assert_eq!(slot.kind(), kind);
            assert!(slot.overflow().is_none());
            assert_eq!(
                slot.site_cache
                    .load(std::sync::atomic::Ordering::Acquire)
                    .is_null(),
                !admitted
            );
            assert_eq!(slot.side_bytes(), if admitted { total } else { 0 });
            assert_eq!(account.snapshot().get(class).current(), slot.side_bytes());
            assert_eq!(
                account.snapshot().get(class).rejections(),
                u64::from(!admitted)
            );
            drop(slot);
            assert_eq!(account.snapshot().get(class).current(), 0);
        }
    }
}

#[test]
fn denied_overflow_falls_back_without_repeated_admission() {
    use otter_resource::{ResourceAccount, ResourceClass, ResourceLimits};

    let mut heap = fresh_heap();
    let receivers = distinct_receivers(&mut heap, 2);
    let class = ResourceClass::SourceModuleBytes;
    let account = ResourceAccount::new(ResourceLimits::builder().limit(class, 0).build());
    let slot = PropertyIcSlot::new(PropertyIcKind::Load, None);
    assert_eq!(
        slot.install(own_load_handler(receivers[0], &heap, "x"), Some(&account)),
        InstallOutcome::Installed
    );
    assert_eq!(
        slot.install(own_load_handler(receivers[1], &heap, "x"), Some(&account)),
        InstallOutcome::BecameMegamorphic
    );
    for _ in 0..2 {
        slot.allocate_site_cache(Some(&account));
        assert_eq!(slot.probe_load(receivers[0], &heap), None);
    }
    assert_eq!(slot.side_bytes(), 0);
    assert_eq!(account.snapshot().get(class).rejections(), 1);
}

#[test]
fn same_receiver_shape_heals_in_place() {
    let mut heap = fresh_heap();
    let obj = object::alloc_object_old_for_fixture(&mut heap).unwrap();
    shaped_data_fixture(obj, &mut heap, "x", Value::boolean(true));
    let slot = PropertyIcSlot::new(PropertyIcKind::Load, None);
    assert_eq!(
        slot.install(own_load_handler(obj, &heap, "x"), None),
        InstallOutcome::Installed
    );
    // Reinstalling the handler the entry already holds changes nothing, so
    // the slot's feedback epoch stays put.
    for _ in 0..7 {
        assert_eq!(
            slot.install(own_load_handler(obj, &heap, "x"), None),
            InstallOutcome::Unchanged
        );
    }
    assert_eq!(slot.entry_count(), 1);
    assert!(!slot.is_megamorphic());
    assert_eq!(slot.stats().load_installs, 1);
}

#[test]
fn generated_inline_pair_names_the_first_own_field_entry() {
    let mut heap = fresh_heap();
    let receivers = distinct_receivers(&mut heap, 2);
    let slot = PropertyIcSlot::new(PropertyIcKind::Load, None);
    assert_eq!(
        slot.inline_shape.load(std::sync::atomic::Ordering::Relaxed),
        super::EMPTY_SHAPE
    );
    slot.install(own_load_handler(receivers[0], &heap, "x"), None);
    slot.install(own_load_handler(receivers[1], &heap, "x"), None);
    let shape = object::keyed_shape(receivers[0], &heap).offset();
    assert_eq!(
        slot.inline_shape.load(std::sync::atomic::Ordering::Relaxed),
        shape
    );
    assert_eq!(
        slot.inline_displacement
            .load(std::sync::atomic::Ordering::Relaxed),
        object::FieldLayout::current().inline_byte(object::FieldLocation::inline(1)),
    );
    assert_eq!(
        slot.inline_field_bank(),
        Some(crate::jit::JitInlineFieldBank::Object)
    );
}

#[test]
fn generated_inline_pair_encodes_the_overflow_cell_displacement() {
    let slot = PropertyIcSlot::new(PropertyIcKind::Load, None);
    let mut handler = IcHandler::fixture_load(128);
    handler.field = object::FieldLocation::overflow(239);
    slot.install(handler, None);
    assert_eq!(
        slot.inline_field_bank(),
        Some(crate::jit::JitInlineFieldBank::Slab)
    );
    assert_eq!(
        !slot
            .inline_displacement
            .load(std::sync::atomic::Ordering::Relaxed),
        object::FieldLayout::current().slab_words_byte + 239 * 8,
    );
}

#[test]
fn chain_proofs_follow_live_positions_and_compiler_snapshots_own_their_cells() {
    use otter_resource::{ResourceAccount, ResourceClass, ResourceLimits};
    use std::sync::Arc;
    let mut heap = fresh_heap();
    let roots = otter_gc::HandleScope::new(heap.handle_stack());
    let mut fixture = || {
        let proto = object::alloc_object_old_for_fixture(&mut heap).unwrap();
        let _proto_root = roots.local(proto, &heap);
        shaped_data_fixture(proto, &mut heap, "y", Value::null());
        let mut receiver = object::alloc_object_old_for_fixture(&mut heap).unwrap();
        let _receiver_root = roots.local(receiver, &heap);
        assert!(object::set_prototype(&mut receiver, &mut heap, Some(proto)).unwrap());
        let Lookup::Absent(Some(validity)) = resolve_atom(receiver, &heap, key(&heap, "x")) else {
            panic!("missing chain proof")
        };
        (receiver, validity)
    };
    let (a, first) = fixture();
    let (b, second) = fixture();
    let class = ResourceClass::SourceModuleBytes;
    let denied = ResourceAccount::new(ResourceLimits::builder().limit(class, 0).build());
    let refused = PropertyIcSlot::new(PropertyIcKind::Load, None);
    let make_a =
        || IcHandler::load_nonexistent(object::keyed_shape(a, &heap), Some(first.clone())).unwrap();
    let make_b = || {
        IcHandler::load_nonexistent(object::keyed_shape(b, &heap), Some(second.clone())).unwrap()
    };
    let initial = Arc::strong_count(&first);
    assert_eq!(
        refused.install(make_a(), Some(&denied)),
        InstallOutcome::BecameMegamorphic
    );
    assert_eq!(refused.side_bytes(), 0);
    assert_eq!(Arc::strong_count(&first), initial);
    let account = ResourceAccount::default();
    let slot = PropertyIcSlot::new(PropertyIcKind::Load, None);
    assert_eq!(
        slot.install(make_a(), Some(&account)),
        InstallOutcome::Installed
    );
    assert!(slot.side_bytes() > 0);
    assert_eq!(
        slot.install(make_b(), Some(&account)),
        InstallOutcome::Installed
    );
    assert_eq!(account.snapshot().get(class).current(), slot.side_bytes());
    let before = slot.consistent_entries().unwrap();
    assert_eq!(before.len(), 2);
    assert_eq!(Arc::strong_count(&first), initial + 2);
    slot.begin_write();
    slot.retain(|index, _| index == 1);
    assert!(slot.consistent_entries().is_none());
    slot.end_write();
    assert_eq!(Arc::strong_count(&first), initial + 1);
    assert_eq!(slot.probe_load(a, &heap), None);
    assert_eq!(slot.probe_load(b, &heap), Some(Value::UNDEFINED));
    let after = slot.consistent_entries().unwrap();
    assert_eq!(after.len(), 1);
    assert!(Arc::ptr_eq(after[0].1.as_ref().unwrap(), &second));
    assert_eq!(after[0].0.validity_word(), second.address() as u64);

    std::thread::scope(|scope| {
        let compiler = scope.spawn(|| {
            for _ in 0..1024 {
                if let Some(entries) = slot.consistent_entries() {
                    for (entry, proof) in entries {
                        assert_eq!(entry.validity_word(), proof.unwrap().address() as u64);
                    }
                }
            }
        });
        for _ in 0..128 {
            slot.install(make_a(), Some(&account));
            slot.begin_write();
            slot.retain(|index, _| index == 0);
            slot.end_write();
        }
        compiler.join().unwrap();
    });
    drop(slot);
    assert_eq!(account.snapshot().get(class).current(), 0);
    assert!(Arc::ptr_eq(before[0].1.as_ref().unwrap(), &first));
    assert!(Arc::ptr_eq(before[1].1.as_ref().unwrap(), &second));
    drop(before);
    assert_eq!(Arc::strong_count(&first), initial);
}

#[test]
fn nonexistent_handler_answers_undefined_until_the_chain_gains_the_key() {
    let mut heap = fresh_heap();
    let roots = otter_gc::HandleScope::new(heap.handle_stack());
    let mut proto = object::alloc_object_old_for_fixture(&mut heap).unwrap();
    let _proto_root = roots.local(proto, &heap);
    shaped_data_fixture(proto, &mut heap, "y", Value::null());
    let mut receiver = object::alloc_object_old_for_fixture(&mut heap).unwrap();
    let _receiver_root = roots.local(receiver, &heap);
    assert!(object::set_prototype(&mut receiver, &mut heap, Some(proto)).unwrap());
    let Lookup::Absent(validity) = resolve_atom(receiver, &heap, key(&heap, "x")) else {
        panic!("expected absent key")
    };
    assert!(validity.is_some(), "an ordinary chain carries its proof");
    let slot = PropertyIcSlot::new(PropertyIcKind::Load, None);
    slot.install(
        IcHandler::load_nonexistent(object::keyed_shape(receiver, &heap), validity).unwrap(),
        None,
    );
    assert_eq!(slot.probe_load(receiver, &heap), Some(Value::undefined()));

    assert!(
        object::ordinary_set_data_property(&mut proto, &mut heap, "x", Value::boolean(true))
            .unwrap()
    );
    assert_eq!(slot.probe_load(receiver, &heap), None, "proof died");
    assert!(!matches!(
        resolve_atom(receiver, &heap, key(&heap, "x")),
        Lookup::Absent(_)
    ));
}

#[test]
fn null_prototype_absence_needs_no_proof() {
    let mut heap = fresh_heap();
    let mut obj = object::alloc_object_old_for_fixture(&mut heap).unwrap();
    assert!(object::set_prototype(&mut obj, &mut heap, None).unwrap());
    shaped_data_fixture(obj, &mut heap, "y", Value::null());
    assert!(matches!(
        resolve_atom(obj, &heap, key(&heap, "x")),
        Lookup::Absent(None)
    ));
    assert!(matches!(
        resolve_atom(obj, &heap, key(&heap, "y")),
        Lookup::Data(_)
    ));
}

#[test]
fn direct_prototype_load_ic_rejects_dictionary_prototype() {
    let mut heap = fresh_heap();
    let fixture_roots = otter_gc::HandleScope::new(heap.handle_stack());
    let mut proto = object::alloc_object_old_for_fixture(&mut heap).unwrap();
    let _proto_root = fixture_roots.local(proto, &heap);
    shaped_data_fixture(proto, &mut heap, "x", Value::boolean(true));
    shaped_data_fixture(proto, &mut heap, "y", Value::null());
    shaped_data_fixture(proto, &mut heap, "z", Value::null());
    let mut receiver = object::alloc_object_old_for_fixture(&mut heap).unwrap();
    let _receiver_root = fixture_roots.local(receiver, &heap);
    assert!(
        object::set_prototype(&mut receiver, &mut heap, Some(proto))
            .expect("fixture prototype transition")
    );
    let resolved =
        crate::cache_ir::resolve_atom_data_slot(receiver, &heap, key(&heap, "x")).expect("load ic");
    let slot = PropertyIcSlot::new(PropertyIcKind::Load, None);
    let handler = IcHandler::load_resolved(object::keyed_shape(receiver, &heap), &resolved)
        .expect("prototype handler");
    assert_eq!(handler.kind, IcHandlerKind::PrototypeField);
    slot.install(handler, None);
    assert_eq!(slot.probe_load(receiver, &heap), Some(Value::boolean(true)));

    assert!(object::delete(&mut proto, &mut heap, "y").expect("non-final property deletion"));
    assert!(
        object::is_dictionary(proto, &heap),
        "actual dictionary holder"
    );
    assert_eq!(
        object::get_own(proto, &heap, "x"),
        Some(Value::boolean(true))
    );
    assert_eq!(slot.probe_load(receiver, &heap), None);
}

#[test]
fn direct_prototype_store_transition_rejects_dictionary_prototype() {
    let mut heap = fresh_heap();
    let fixture_roots = otter_gc::HandleScope::new(heap.handle_stack());
    let mut proto = object::alloc_object_old_for_fixture(&mut heap).unwrap();
    let _proto_root = fixture_roots.local(proto, &heap);
    shaped_data_fixture(proto, &mut heap, "x", Value::boolean(true));
    shaped_data_fixture(proto, &mut heap, "y", Value::null());
    shaped_data_fixture(proto, &mut heap, "z", Value::null());
    let mut first = object::alloc_object_old_for_fixture(&mut heap).unwrap();
    let _first_root = fixture_roots.local(first, &heap);
    assert!(
        object::set_prototype(&mut first, &mut heap, Some(proto))
            .expect("fixture prototype transition")
    );
    let from_shape = object::keyed_shape(first, &heap);
    let property = key(&heap, "x");
    let transition = object::capture_store_property_transition(
        first,
        &mut heap,
        property,
        &Value::boolean(false),
    )
    .expect("store transition");
    assert!(
        matches!(transition.target, object::TransitionTarget::Dictionary(_)),
        "VM dictionary replay"
    );
    let handler = IcHandler::store_transition(&heap, from_shape, &transition).expect("transition");
    assert!(handler.owner.is_null());
    assert_eq!(handler.field, object::FieldLocation::from_cache_key(0));
    let slot = PropertyIcSlot::new(PropertyIcKind::Store, None);
    slot.install(handler, None);
    let mut second = object::alloc_object_old_for_fixture(&mut heap).unwrap();
    let _second_root = fixture_roots.local(second, &heap);
    assert!(
        object::set_prototype(&mut second, &mut heap, Some(proto))
            .expect("fixture prototype transition")
    );
    assert_eq!(object::keyed_shape(second, &heap), from_shape);

    assert!(object::delete(&mut proto, &mut heap, "y").expect("non-final property deletion"));
    assert!(
        object::is_dictionary(proto, &heap),
        "actual dictionary holder"
    );
    assert!(
        !slot
            .probe_store(second, &mut heap, Value::null())
            .finish(second, &mut heap, property, Value::null())
            .expect("store allocation")
    );
    assert_eq!(object::get_own(second, &heap, "x"), None);
}

#[test]
fn dictionary_store_replay_assigns_distinct_structural_ids() {
    let mut heap = fresh_heap();
    let roots = otter_gc::HandleScope::new(heap.handle_stack());
    let mut ids = Vec::new();
    for name in ["x", "y"] {
        let property = key(&heap, name);
        let sample = object::alloc_object_old_for_fixture(&mut heap).unwrap();
        let _sample_root = roots.local(sample, &heap);
        let source = object::keyed_shape(sample, &heap);
        let transition = object::capture_store_property_transition(
            sample,
            &mut heap,
            property,
            &Value::boolean(true),
        )
        .expect("captured dictionary append");
        assert!(matches!(
            transition.target,
            object::TransitionTarget::Dictionary(_)
        ));
        let slot = PropertyIcSlot::new(PropertyIcKind::Store, None);
        slot.install(
            IcHandler::store_transition(&heap, source, &transition).expect("dictionary handler"),
            None,
        );
        let receiver = object::alloc_object_old_for_fixture(&mut heap).unwrap();
        let _receiver_root = roots.local(receiver, &heap);
        assert_eq!(object::keyed_shape(receiver, &heap), source);
        let pending = slot.probe_store(receiver, &mut heap, Value::FALSE);
        assert!(matches!(pending, NamedStore::Transition(_)));
        assert_eq!(object::get_own(receiver, &heap, name), None);
        assert!(
            pending
                .finish(receiver, &mut heap, property, Value::FALSE)
                .expect("dictionary transition")
        );
        assert!(object::is_dictionary(receiver, &heap));
        assert_eq!(
            object::get_own(receiver, &heap, name),
            Some(Value::boolean(false))
        );
        let id = object::shape_id(receiver, &heap);
        assert_ne!(id, object::ShapeId::UNASSIGNED);
        assert_ne!(
            id,
            object::shape_body::id_of(object::shape(receiver, &heap))
        );
        ids.push(id);
    }
    assert_ne!(
        ids[0], ids[1],
        "different keys have distinct structural ids"
    );
}

#[test]
fn deep_prototype_proof_is_shared_and_retires_on_shadowing() {
    let mut heap = fresh_heap();
    let fixture_roots = otter_gc::HandleScope::new(heap.handle_stack());
    let holder = object::alloc_object_old_for_fixture(&mut heap).unwrap();
    let _holder_root = fixture_roots.local(holder, &heap);
    shaped_data_fixture(holder, &mut heap, "x", Value::boolean(true));
    let mut first = holder;
    let mut middle = holder;
    for depth in 0..12 {
        let mut next = object::alloc_object_old_for_fixture(&mut heap).unwrap();
        let _next_root = fixture_roots.local(next, &heap);
        assert!(
            object::set_prototype(&mut next, &mut heap, Some(first))
                .expect("fixture prototype transition")
        );
        first = next;
        if depth == 5 {
            middle = next;
        }
    }
    let mut receiver = object::alloc_object_old_for_fixture(&mut heap).unwrap();
    let _receiver_root = fixture_roots.local(receiver, &heap);
    let mut sibling = object::alloc_object_old_for_fixture(&mut heap).unwrap();
    let _sibling_root = fixture_roots.local(sibling, &heap);
    assert!(
        object::set_prototype(&mut receiver, &mut heap, Some(first))
            .expect("fixture prototype transition")
    );
    assert!(
        object::set_prototype(&mut sibling, &mut heap, Some(first))
            .expect("fixture prototype transition")
    );
    let resolved =
        crate::cache_ir::resolve_atom_data_slot(receiver, &heap, key(&heap, "x")).unwrap();
    let shared = crate::cache_ir::resolve_atom_data_slot(sibling, &heap, key(&heap, "x")).unwrap();
    let old = resolved.validity.clone().unwrap();
    assert!(std::sync::Arc::ptr_eq(
        &old,
        shared.validity.as_ref().unwrap()
    ));
    let slot = PropertyIcSlot::new(PropertyIcKind::Load, None);
    slot.install(
        IcHandler::load_resolved(object::keyed_shape(receiver, &heap), &resolved).unwrap(),
        None,
    );
    assert_eq!(slot.probe_load(receiver, &heap), Some(Value::boolean(true)));
    assert!(
        object::define_own_property_in_place(
            &mut middle,
            &mut heap,
            "x",
            PropertyDescriptor::data(Value::boolean(false), true, true, true)
        )
        .expect("fixture property allocation")
    );
    assert!(!old.is_valid());
    assert_eq!(slot.probe_load(receiver, &heap), None);
    let rebuilt = object::prototype_validity::chain_validity(first, &heap).unwrap();
    assert!(rebuilt.is_valid());
    assert_ne!(old.address(), rebuilt.address());
    assert_eq!(
        object::get(receiver, &heap, "x"),
        Some(Value::boolean(false))
    );
}

#[test]
fn existing_own_store_candidate_rejects_non_writable_data() {
    let mut heap = fresh_heap();
    let fixture_roots = otter_gc::HandleScope::new(heap.handle_stack());
    let obj = object::alloc_object_old_for_fixture(&mut heap).unwrap();
    let _obj_root = fixture_roots.local(obj, &heap);
    assert!(
        object::define_own_property(
            obj,
            &mut heap,
            "x",
            PropertyDescriptor::data(Value::boolean(true), false, true, true),
        )
        .expect("descriptor fixture allocation")
    );
    assert!(IcHandler::store_existing(obj, &heap, key(&heap, "x")).is_none());
}

#[test]
fn opaque_lookup_state_rejects_ordinary_slot_attachment_and_replay() {
    let mut heap = fresh_heap();
    let fixture_roots = otter_gc::HandleScope::new(heap.handle_stack());
    let mut obj = object::alloc_object_old_for_fixture(&mut heap).unwrap();
    let _obj_root = fixture_roots.local(obj, &heap);
    shaped_data_fixture(obj, &mut heap, "x", Value::boolean(true));
    let load = PropertyIcSlot::new(PropertyIcKind::Load, None);
    load.install(own_load_handler(obj, &heap, "x"), None);
    let store = PropertyIcSlot::new(PropertyIcKind::Store, None);
    store.install(
        IcHandler::store_existing(obj, &heap, key(&heap, "x")).unwrap(),
        None,
    );

    // The mapped-arguments producer changes immutable shape state; the
    // retained ordinary handlers cannot authorize that new lookup model.
    let before = object::keyed_shape(obj, &heap);
    install_mapped_lookup(&mut obj, &mut heap);
    assert_ne!(object::keyed_shape(obj, &heap), before);

    assert!(crate::cache_ir::resolve_atom_data_slot(obj, &heap, key(&heap, "x")).is_none());
    assert!(IcHandler::store_existing(obj, &heap, key(&heap, "x")).is_none());
    assert_eq!(load.probe_load(obj, &heap), None);
    assert!(matches!(
        store.probe_store(obj, &mut heap, Value::FALSE),
        NamedStore::Miss
    ));
    assert_eq!(object::get_own(obj, &heap, "x"), Some(Value::boolean(true)));
}

#[test]
fn store_handlers_skip_prototype_role_receivers() {
    let mut heap = fresh_heap();
    let roots = otter_gc::HandleScope::new(heap.handle_stack());
    let proto = object::alloc_object_old_for_fixture(&mut heap).unwrap();
    let _proto_root = roots.local(proto, &heap);
    shaped_data_fixture(proto, &mut heap, "x", Value::boolean(true));
    let mut receiver = object::alloc_object_old_for_fixture(&mut heap).unwrap();
    let _receiver_root = roots.local(receiver, &heap);
    assert!(object::set_prototype(&mut receiver, &mut heap, Some(proto)).unwrap());
    assert!(object::state(proto, &heap).is_prototype());
    assert!(IcHandler::store_existing(proto, &heap, key(&heap, "x")).is_none());
}

fn proof_for_test(
    cell: &std::sync::Arc<object::prototype_validity::PrototypeValidity>,
) -> Option<crate::jit::JitPrototypeValidity> {
    cell.is_valid().then_some(crate::jit::JitPrototypeValidity {
        address: cell.address(),
        identity: cell.identity(),
    })
}

#[test]
fn jit_snapshot_lowers_own_load_and_store_handlers() {
    let mut interpreter = crate::Interpreter::new().expect("fixture interpreter bootstrap");
    let mut obj = object::alloc_object_old_for_fixture(interpreter.gc_heap_mut()).unwrap();
    interpreter
        .create_data_property(&mut obj, "x", Value::boolean(true))
        .unwrap();
    let heap = interpreter.gc_heap();
    let handle = object::keyed_shape(obj, heap);
    assert!(!handle.is_null());
    let atom = heap.read_payload(handle, object::ShapeBody::transition_atom);
    let property = AtomizedPropertyKey::new(PropertyAtom::new(atom), "x");
    let shape = handle.offset();
    let resolved = crate::cache_ir::resolve_atom_data_slot(obj, heap, property).unwrap();
    let load = PropertyIcSlot::new(PropertyIcKind::Load, None);
    load.install(IcHandler::load_resolved(handle, &resolved).unwrap(), None);
    let programs = load
        .jit_programs(
            atom.raw(),
            &mut (
                |s: crate::object::ShapeHandle| Some(s.offset()),
                proof_for_test,
            ),
        )
        .expect("own-load snapshot");
    assert_eq!(
        programs[0].ops.as_ref(),
        &[
            JitCacheIrOp::GuardShape { object: 0, shape },
            JitCacheIrOp::GuardAtomSlot {
                object: 0,
                atom: atom.raw(),
                field: object::FieldLocation::inline(0),
                writable: false,
            },
            JitCacheIrOp::LoadField {
                object: 0,
                field: object::FieldLocation::inline(0),
            },
        ]
    );

    let store = PropertyIcSlot::new(PropertyIcKind::Store, None);
    store.install(
        IcHandler::store_existing(obj, heap, property).unwrap(),
        None,
    );
    let programs = store
        .jit_programs(
            atom.raw(),
            &mut (
                |s: crate::object::ShapeHandle| Some(s.offset()),
                proof_for_test,
            ),
        )
        .expect("own-store snapshot");
    assert_eq!(
        programs[0].ops.as_ref(),
        &[
            JitCacheIrOp::GuardShape { object: 0, shape },
            JitCacheIrOp::GuardAtomSlot {
                object: 0,
                atom: atom.raw(),
                field: object::FieldLocation::inline(0),
                writable: true,
            },
            JitCacheIrOp::StoreField {
                object: 0,
                field: object::FieldLocation::inline(0),
            },
        ]
    );
}

#[test]
fn jit_snapshot_lowers_prototype_handler_through_its_holder_root() {
    let mut interpreter = crate::Interpreter::new().expect("fixture interpreter bootstrap");
    let mut proto = object::alloc_object_old_for_fixture(interpreter.gc_heap_mut()).unwrap();
    interpreter
        .create_data_property(&mut proto, "x", Value::boolean(true))
        .unwrap();
    let mut receiver = object::alloc_object_old_for_fixture(interpreter.gc_heap_mut()).unwrap();
    assert!(
        object::set_prototype(&mut receiver, interpreter.gc_heap_mut(), Some(proto))
            .expect("fixture prototype transition")
    );
    let heap = interpreter.gc_heap();
    let receiver_handle = object::keyed_shape(receiver, heap);
    let holder_root = object::cached_instance_root(proto, heap).unwrap();
    let atom = heap.read_payload(
        object::keyed_shape(proto, heap),
        object::ShapeBody::transition_atom,
    );
    let property = AtomizedPropertyKey::new(PropertyAtom::new(atom), "x");
    let resolved = crate::cache_ir::resolve_atom_data_slot(receiver, heap, property).unwrap();
    let slot = PropertyIcSlot::new(PropertyIcKind::Load, None);
    slot.install(
        IcHandler::load_resolved(receiver_handle, &resolved).unwrap(),
        None,
    );
    assert_eq!(holder_root, receiver_handle, "the empty instance root");
    assert!(
        slot.jit_programs(
            atom.raw(),
            &mut (|_: crate::object::ShapeHandle| None, proof_for_test)
        )
        .is_none(),
        "an unnameable receiver drops the entry"
    );
    let program = slot
        .jit_programs(
            atom.raw(),
            &mut (
                |s: crate::object::ShapeHandle| Some(s.offset()),
                proof_for_test,
            ),
        )
        .expect("prototype-load snapshot");
    assert_eq!(
        program[0].ops.as_ref(),
        &[
            JitCacheIrOp::GuardShape {
                object: 0,
                shape: receiver_handle.offset(),
            },
            JitCacheIrOp::GuardPrototypeValidity {
                validity: proof_for_test(resolved.validity.as_ref().unwrap()).unwrap()
            },
            JitCacheIrOp::LoadPrototypeHolder {
                root: holder_root.offset(),
                result: 1
            },
            JitCacheIrOp::LoadField {
                object: 1,
                field: object::FieldLocation::inline(0),
            },
        ]
    );
}

#[test]
fn jit_snapshot_preserves_transition_guards_and_publication() {
    let mut interpreter = crate::Interpreter::new().expect("fixture interpreter bootstrap");
    let mut obj = object::alloc_object_old_for_fixture(interpreter.gc_heap_mut()).unwrap();
    assert!(object::set_prototype(&mut obj, interpreter.gc_heap_mut(), None).unwrap());
    interpreter
        .create_data_property(&mut obj, "prefix", Value::boolean(false))
        .unwrap();
    let from_handle = object::keyed_shape(obj, interpreter.gc_heap());
    let mut value = Value::boolean(true);
    let to_handle = interpreter
        .shape_child_rooting_object_value(from_handle, "x", &mut obj, &mut value)
        .unwrap();
    let atom = interpreter
        .gc_heap()
        .read_payload(to_handle, object::ShapeBody::transition_atom);
    let property = AtomizedPropertyKey::new(PropertyAtom::new(atom), "x");
    let transition = object::capture_store_property_transition_with_shape(
        &mut obj,
        interpreter.gc_heap_mut(),
        property,
        &mut value,
        to_handle,
    )
    .expect("own-add preparation")
    .expect("resident own-add transition");
    assert!(matches!(
        transition.kind,
        object::StorePropertyTransitionKind::OwnAdd
    ));
    let slot = PropertyIcSlot::new(PropertyIcKind::Store, None);
    slot.install(
        IcHandler::store_transition(interpreter.gc_heap(), from_handle, &transition).unwrap(),
        None,
    );
    let program = slot
        .jit_programs(
            atom.raw(),
            &mut (
                |s: crate::object::ShapeHandle| Some(s.offset()),
                proof_for_test,
            ),
        )
        .expect("complete add-transition snapshot");
    assert_eq!(
        program[0].ops.as_ref(),
        &[
            JitCacheIrOp::GuardShape {
                object: 0,
                shape: from_handle.offset(),
            },
            JitCacheIrOp::GuardPrototypeNull { object: 0 },
            JitCacheIrOp::GuardExtensible {
                object: 0,
                field: object::FieldLocation::inline(1),
            },
            JitCacheIrOp::StoreField {
                object: 0,
                field: object::FieldLocation::inline(1),
            },
            JitCacheIrOp::PublishShape {
                object: 0,
                shape: to_handle.offset(),
            },
        ]
    );
}

#[test]
fn settled_overwrite_evicts_superseded_transition_at_capacity() {
    let mut interpreter = crate::Interpreter::new().expect("fixture interpreter bootstrap");
    let slot = PropertyIcSlot::new(PropertyIcKind::Store, None);
    let mut settled = Vec::new();
    let mut atom = AtomId::from_global(0);
    // Four distinct source shapes, each appending `x` once: the site fills to
    // capacity with append transitions keyed on the pre-transition shapes.
    for prefix in 0..4 {
        let mut obj = object::alloc_object_old_for_fixture(interpreter.gc_heap_mut()).unwrap();
        assert!(object::set_prototype(&mut obj, interpreter.gc_heap_mut(), None).unwrap());
        for p in 0..prefix {
            interpreter
                .create_data_property(&mut obj, &format!("p{p}"), Value::boolean(false))
                .unwrap();
        }
        let from_handle = object::keyed_shape(obj, interpreter.gc_heap());
        let mut value = Value::number_i32(1);
        let to_handle = interpreter
            .shape_child_rooting_object_value(from_handle, "x", &mut obj, &mut value)
            .unwrap();
        atom = interpreter
            .gc_heap()
            .read_payload(to_handle, object::ShapeBody::transition_atom);
        let property = AtomizedPropertyKey::new(PropertyAtom::new(atom), "x");
        let transition = object::capture_store_property_transition_with_shape(
            &mut obj,
            interpreter.gc_heap_mut(),
            property,
            &mut value,
            to_handle,
        )
        .expect("own-add preparation")
        .expect("resident own-add transition");
        assert_eq!(
            slot.install(
                IcHandler::store_transition(interpreter.gc_heap(), from_handle, &transition)
                    .unwrap(),
                None
            ),
            InstallOutcome::Installed
        );
        settled.push(obj);
    }
    assert_eq!(slot.entry_count(), 4);
    assert!(!slot.is_megamorphic());
    // Each receiver now permanently holds `x`. Its settled own-field overwrite
    // supersedes the append transition that produced its shape, so the site
    // stays polymorphic-4 instead of going terminally megamorphic.
    let property = AtomizedPropertyKey::new(PropertyAtom::new(atom), "x");
    for obj in &settled {
        let handler =
            IcHandler::store_existing(*obj, interpreter.gc_heap(), property).expect("settled slot");
        assert_eq!(handler.kind, IcHandlerKind::StoreField);
        assert_eq!(slot.install(handler, None), InstallOutcome::Installed);
        assert!(!slot.is_megamorphic());
        assert_eq!(slot.entry_count(), 4);
    }
    assert_eq!(slot.stats().store_disables, 0);
    assert!(
        slot.live()
            .all(|entry| entry.kind() == IcHandlerKind::StoreField),
        "every surviving entry is a plain own-field store"
    );
}

#[test]
fn full_collection_forgets_entries_naming_dead_shapes() {
    let mut heap = fresh_heap();
    let slot = PropertyIcSlot::new(PropertyIcKind::Load, None);
    {
        let roots = otter_gc::HandleScope::new(heap.handle_stack());
        let obj = object::alloc_object_old_for_fixture(&mut heap).unwrap();
        let _root = roots.local(obj, &heap);
        shaped_data_fixture(obj, &mut heap, "z", Value::null());
        shaped_data_fixture(obj, &mut heap, "own", Value::null());
        let resolved = crate::cache_ir::resolve_atom_data_slot(obj, &heap, key(&heap, "own"))
            .expect("own data");
        slot.install(
            IcHandler::load_resolved(object::keyed_shape(obj, &heap), &resolved).unwrap(),
            None,
        );
    }
    assert_eq!(slot.entry_count(), 1);
    // The turn that built the shapes ends; only its pins kept them strong.
    crate::object::shape_interner::ShapeInterner::unpin_turn_shapes(&heap);
    let mut no_roots = |_: &mut otter_gc::BodyTracer<'_>| {};
    heap.mark_phase(&mut no_roots).expect("mark phase");
    slot.sweep_dead(&heap);
    heap.sweep_phase();
    assert_eq!(slot.entry_count(), 0, "unreached receiver shape pruned");
    assert_eq!(
        slot.inline_shape.load(std::sync::atomic::Ordering::Relaxed),
        super::EMPTY_SHAPE
    );
}

#[test]
fn storage_projection_codec_and_own_array_domain_are_disjoint() {
    use super::PropertyStorageProjection as Projection;
    for projection in [
        Projection::Receiver,
        Projection::LookupStart,
        Projection::ArrayExpando,
        Projection::TypedArrayStart,
    ] {
        assert_eq!(
            Projection::decode_key(projection.encode_key(128)),
            Some((projection, 128))
        );
    }
    for invalid in [0, 1, 2, 3, 4, 127, 132, super::EMPTY_SHAPE] {
        assert_eq!(Projection::decode_key(invalid), None);
    }
    let mut heap = fresh_heap();
    let bag = object::alloc_object_old_for_fixture(&mut heap).unwrap();
    shaped_data_fixture(bag, &mut heap, "x", Value::number_i32(9));
    let slot = PropertyIcSlot::new(PropertyIcKind::Load, None);
    slot.install(
        own_load_handler(bag, &heap, "x")
            .projected(Projection::ArrayExpando)
            .unwrap(),
        None,
    );
    assert_eq!(
        slot.probe_load(bag, &heap),
        None,
        "storage key cannot masquerade as ordinary receiver feedback"
    );
    assert_eq!(
        slot.probe_projected_load(bag, Projection::LookupStart, &heap),
        None
    );
    assert_eq!(
        slot.probe_projected_load(bag, Projection::ArrayExpando, &heap),
        Some(LoadHit::Value(Value::number_i32(9)))
    );
    assert!(
        slot.consistent_mono_own_field().is_none(),
        "bag shape is not an Array receiver shape"
    );
    let crate::inspect::IcSiteState::Polymorphic { entries } = slot.snapshot_state() else {
        panic!("installed projected entry");
    };
    assert_eq!(entries[0].storage_projection, Projection::ArrayExpando);
    assert_eq!(
        entries[0].storage_shape_id,
        object::shape_body::id_of(object::shape(bag, &heap)).raw()
    );
    let programs = slot
        .jit_programs(
            key(&heap, "x").atom().id().raw(),
            &mut (
                |shape: crate::object::ShapeHandle| Some(shape.offset()),
                |_: &std::sync::Arc<crate::object::prototype_validity::PrototypeValidity>| None,
            ),
        )
        .unwrap();
    assert!(matches!(
        programs[0].ops.first(),
        Some(JitCacheIrOp::LoadArrayExpando {
            object: 0,
            result: 1,
            ..
        })
    ));
    assert!(matches!(
        programs[0].ops.last(),
        Some(JitCacheIrOp::LoadField { object: 1, .. })
    ));
    assert!(
        IcHandler::load_nonexistent(object::shape(bag, &heap), None)
            .unwrap()
            .projected(Projection::ArrayExpando)
            .is_none(),
        "null bag prototype is not Array absence"
    );
}

#[test]
fn projected_array_overwrite_uses_bag_field_authority() {
    use super::PropertyStorageProjection as Projection;
    let mut heap = fresh_heap();
    let bag = object::alloc_object_old_for_fixture(&mut heap).unwrap();
    shaped_data_fixture(bag, &mut heap, "x", Value::null());
    let slot = PropertyIcSlot::new(PropertyIcKind::Store, None);
    let handler = IcHandler::store_existing(bag, &heap, key(&heap, "x"))
        .unwrap()
        .projected(Projection::ArrayExpando)
        .unwrap();
    slot.install(handler, None);
    assert!(!slot.probe_projected_store(bag, Projection::Receiver, &mut heap, Value::TRUE));
    assert!(slot.probe_projected_store(bag, Projection::ArrayExpando, &mut heap, Value::TRUE));
    assert_eq!(object::load_proven_data_slot(bag, &heap, 0), Value::TRUE);
    let programs = slot
        .jit_programs(
            key(&heap, "x").atom().id().raw(),
            &mut (
                |shape: crate::object::ShapeHandle| Some(shape.offset()),
                |_: &std::sync::Arc<crate::object::prototype_validity::PrototypeValidity>| None,
            ),
        )
        .unwrap();
    assert!(matches!(
        programs[0].ops.last(),
        Some(JitCacheIrOp::StoreField { object: 1, .. })
    ));
}

/// An ordinary object a keyed store loop built past the fast-property soft
/// limit, which leaves it in dictionary mode.
fn keyed_dictionary(vm: &mut crate::Interpreter, keys: usize, base: i32) -> object::JsObject {
    let mut built = vm.alloc_bare_object().expect("object");
    for index in 0..keys {
        object::normalize_before_keyed_addition(
            &mut built,
            vm.gc_heap_mut(),
            crate::property_atom::AtomId::NONE,
        )
        .expect("keyed add");
        vm.create_data_property(
            &mut built,
            &format!("k{index}"),
            Value::number_i32(base + index as i32),
        )
        .expect("keyed property");
    }
    assert!(object::is_dictionary(built, vm.gc_heap()));
    built
}

#[test]
fn dictionary_receivers_of_one_shape_share_a_key_table_handler() {
    let mut vm = crate::Interpreter::new().expect("fixture interpreter bootstrap");
    let scope = otter_gc::HandleScope::new(vm.gc_heap().handle_stack());
    let first = keyed_dictionary(&mut vm, 20, 0);
    let first_root = scope.local(first, vm.gc_heap());
    let second = keyed_dictionary(&mut vm, 24, 100);
    let second_root = scope.local(second, vm.gc_heap());
    let mut first = Value::from_local(vm.gc_heap(), &first_root)
        .as_object()
        .unwrap();
    let shape = object::shape(first, vm.gc_heap());
    assert_eq!(object::shape(second, vm.gc_heap()), shape);
    let atom = crate::isolate_names::names_mut(vm.gc_heap_mut()).intern("k3");
    let property = AtomizedPropertyKey::new(PropertyAtom::new(atom), "k3");
    match vm.resolve_property_load(first, property) {
        crate::property_cache::PropertyLoad::Data(resolved) => {
            assert_eq!((resolved.hops, resolved.value), (0, Value::number_i32(3)));
            assert!(
                !resolved.is_writable,
                "a dictionary slot is written by its table"
            );
        }
        _ => panic!("own dictionary data resolves"),
    }

    // The receivers' `null` prototype, which their shape fixes, proves the
    // key absent past their tables without a chain proof.
    let chain = vm.dictionary_chain(first, property);
    assert!(matches!(chain, Lookup::Absent(None)));
    let slot = PropertyIcSlot::new(PropertyIcKind::Load, None);
    let handler = IcHandler::load_dictionary(shape, atom, &chain).expect("dictionary handler");
    assert_eq!(slot.install(handler, None), InstallOutcome::Installed);
    let heap = vm.gc_heap();
    assert_eq!(slot.probe_load(first, heap), Some(Value::number_i32(3)));
    assert_eq!(slot.probe_load(second, heap), Some(Value::number_i32(103)));
    let programs = slot
        .jit_programs(
            atom.raw(),
            &mut (
                |s: crate::object::ShapeHandle| Some(s.offset()),
                proof_for_test,
            ),
        )
        .expect("dictionary snapshot");
    assert_eq!(
        programs[0].ops.as_ref(),
        &[
            JitCacheIrOp::GuardShape {
                object: 0,
                shape: shape.offset(),
            },
            JitCacheIrOp::LoadDictionaryField {
                object: 0,
                atom: atom.raw(),
            },
        ]
    );
    assert!(
        matches!(
            programs[1].ops.as_ref(),
            [
                JitCacheIrOp::GuardShape { object: 0, .. },
                JitCacheIrOp::GuardDictionaryAbsent { object: 0, .. },
                JitCacheIrOp::LoadUndefined,
            ]
        ),
        "a key the table lacks takes the shape-proved absence"
    );

    // A key both tables lack resolves once and the shared row, keyed by the
    // shape every receiver shares, answers the other receiver.
    let missing = crate::isolate_names::names_mut(vm.gc_heap_mut()).intern("zz");
    let missing = AtomizedPropertyKey::new(PropertyAtom::new(missing), "zz");
    assert!(matches!(
        vm.resolve_property_load(first, missing),
        crate::property_cache::PropertyLoad::Absent(None)
    ));
    assert!(matches!(
        vm.cached_roots()
            .property_cache
            .probe_dictionary_chain(second, vm.gc_heap(), missing),
        Some(Lookup::Absent(None))
    ));

    assert!(object::delete(&mut first, vm.gc_heap_mut(), "k3").unwrap());
    let heap = vm.gc_heap();
    let second = Value::from_local(heap, &second_root).as_object().unwrap();
    assert_eq!(object::shape(first, heap), shape);
    assert_eq!(
        slot.probe_load(first, heap),
        Some(Value::undefined()),
        "a deleted key reads the chain's absence"
    );
    assert_eq!(slot.probe_load(second, heap), Some(Value::number_i32(103)));
}

#[test]
fn linked_miss_coordinates_and_element_indices_are_disjoint() {
    let named = PropertyIcSlot::new(PropertyIcKind::Load, std::num::NonZeroU32::new(u32::MAX));
    named.bind_site(u32::MAX, u32::MAX - 1, 41);
    assert!(
        !named
            .bind_keyed_atom(AtomId::from_global(67), Some(11), None)
            .local
    );
    assert_eq!(
        super::PropertySite(
            named
                .site_or_index
                .load(std::sync::atomic::Ordering::Relaxed)
        ),
        super::PropertySite::new(u32::MAX, u32::MAX - 1)
    );
    assert_eq!(named.named_site(), Some((u32::MAX - 1) as usize));
    assert_eq!(named.keyed_guard(), None);
    assert_eq!(named.stats().load_disables, 0);

    for index in [None, Some(0), Some(i32::MAX as u32)] {
        let element = PropertyIcSlot::new(PropertyIcKind::Store, None);
        assert!(
            element
                .bind_keyed_atom(AtomId::from_global(67), index, None)
                .local
        );
        let guard = match index {
            Some(index) => JitKeyedName::Index {
                index: index as i32,
            },
            None => JitKeyedName::Cell(JitKeyAtom::String(67)),
        };
        assert_eq!(
            element.keyed_guard(),
            Some((AtomId::from_global(67), guard))
        );
        assert_eq!(element.named_site(), None);
        assert_eq!(element.stats().store_disables, 0);
        for atom in [68, 69, 67] {
            assert!(
                !element
                    .bind_keyed_atom(AtomId::from_global(atom), index, None)
                    .local
            );
            assert_eq!(element.keyed_guard(), None);
            assert_eq!(element.stats().store_disables, 1);
        }
    }
}

#[test]
fn named_miss_identity_is_one_aligned_word_and_preserves_both_coordinates() {
    use super::PropertySite;
    use std::sync::atomic::Ordering;

    assert_eq!(size_of::<PropertySite>(), 8);
    assert_eq!(PropertyIcSlot::LAYOUT.site_byte % 8, 0);
    for (id, pc) in [(0, 0), (1, 0), (0, 1), (u32::MAX, 0xfedc_ba98)] {
        let slot = PropertyIcSlot::new(PropertyIcKind::Load, std::num::NonZeroU32::new(3));
        slot.bind_site(id, pc, 17);
        assert_eq!(slot.named_site(), Some(2));
        let site = PropertySite(slot.site_or_index.load(Ordering::Relaxed));
        assert_eq!(site.coordinates(), (id, pc));
        assert_eq!(site, PropertySite::new(id, pc));
        assert_eq!(slot.keyed_guard(), None);
    }
}

#[test]
fn stable_atom_outlives_twelve_shapes_but_not_another_key() {
    let mut heap = fresh_heap();
    let x = key(&heap, "x").atom().id();
    let y = key(&heap, "y").atom().id();
    let slot = PropertyIcSlot::new(PropertyIcKind::Load, None);
    assert_eq!(slot.side_bytes(), 0);
    for (i, obj) in distinct_receivers(&mut heap, 12).into_iter().enumerate() {
        let binding = slot.bind_keyed_atom(x, None, None);
        assert_eq!(binding.changed, i == 0);
        assert_eq!(binding.local, i <= 4);
        if binding.local {
            slot.install(own_load_handler(obj, &heap, "x"), None);
        }
        assert_eq!(
            slot.keyed_guard(),
            Some((x, JitKeyedName::Cell(JitKeyAtom::String(x.raw()))))
        );
        if i == 0 {
            assert_eq!(slot.side_bytes(), 0);
        }
    }
    assert!(slot.is_megamorphic());
    let bytes = slot.side_bytes();
    let conflict = slot.bind_keyed_atom(y, None, None);
    assert!(conflict.changed && !conflict.local);
    assert_eq!(slot.keyed_guard(), None);
    assert!(!slot.bind_keyed_atom(x, None, None).changed);
    assert_eq!(slot.side_bytes(), bytes);
    assert_eq!(slot.stats().load_disables, 1);
}

#[test]
fn numeric_and_text_spelling_share_handlers_and_drop_integer_only_evidence() {
    let slot = PropertyIcSlot::new(PropertyIcKind::Load, None);
    let atom = AtomId::from_global(7);
    assert!(slot.bind_keyed_atom(atom, Some(12), None).local);
    assert_eq!(
        slot.keyed_guard(),
        Some((atom, JitKeyedName::Index { index: 12 }))
    );
    let text = slot.bind_keyed_atom(atom, None, None);
    assert!(text.local && text.changed);
    assert!(!slot.bind_keyed_atom(atom, Some(12), None).changed);
    assert_eq!(
        slot.keyed_guard(),
        Some((atom, JitKeyedName::Cell(JitKeyAtom::String(atom.raw()))))
    );
    assert!(!slot.bind_keyed_atom(AtomId::NONE, None, None).local);
    assert_eq!(slot.keyed_guard(), None);
}
