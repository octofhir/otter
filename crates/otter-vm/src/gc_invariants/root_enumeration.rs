//! Root coverage for [crate::gc_trace::HeapRoots].
//!
//! This module tests the root families that are live in the current VM:
//! globals, arrays, collections, weak registries, promises, iterators,
//! generators, callables, and error registries. Symbols remain interned leaf
//! values, so they do not need GC slot coverage here.
//!
//! # Mapping
//!
//! | Root | Invariant |
//! | --- | --- |
//! | turn state | moves without a registered interpreter |
//! | global-lexical cell | unrooted cells are reclaimed |
//! | context | a rooted chain keeps its slots, parent, and extension alive; an unrooted one is reclaimed |
//! | global object | global properties keep values alive |
//! | array element | element slots trace values |
//! | map entry | key/value slots trace values |
//! | weak-map / weak-set | keys stay weak; live keys update values |
//! | weak-ref / finalization registry | targets stay weak; jobs keep held values |
//! | promise / iterator / generator | async state traces parked values |
//! | microtask queue | queued jobs trace argument values |
//! | symbol registry | out of scope while symbols stay leaf interned values |
//! | error-class registry | constructor/prototype registries are roots |
//!
//! # See also
//!
//! - The sibling `callable_and_regexp_roots` tests cover callable and RegExp bodies.

use crate::Interpreter;

/// Active realm slots belong to the heap even with no dispatch registered.
#[test]
fn active_realm_roots_move_without_interpreter_publication() {
    let mut vm = Interpreter::new().unwrap();
    vm.gc_heap.set_gc_stress(0, false);
    let subjects = [
        vm.global_this(),
        vm.realm_intrinsics().array_prototype().unwrap(),
        vm.error_classes().constructor(crate::ErrorKind::TypeError),
    ]
    .map(|handle| otter_gc::GcEdge::from_gc(handle).unwrap());
    let mut found = [false; 3];
    otter_gc::RootStorage::mark(crate::gc_trace::HeapRoots::of(vm.gc_heap()), &mut |edge| {
        for (seen, subject) in found.iter_mut().zip(subjects) {
            *seen |= edge == subject;
        }
    });
    assert_eq!(found, [true; 3]);
    let slot = vm.jit_global_this_offset_addr();
    let fresh = vm.alloc_bare_object().unwrap();
    vm.cached_roots().realm.global_this.set(fresh);
    assert!(!vm.gc_heap.has_extra_roots());
    vm.gc_heap.collect_minor(otter_gc::EmptyRoots).unwrap();
    assert_ne!(vm.global_this().offset(), fresh.offset());
    assert_eq!(vm.jit_global_this_offset_addr(), slot);
}

#[test]
fn pending_uncaught_throw_is_enumerated_as_a_root() {
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let thrown = crate::object::alloc_fixture_object_with_roots(interp.gc_heap_mut(), &mut |_| {})
        .expect("alloc object");
    interp.set_pending_uncaught_throw(crate::Value::object(thrown));

    let mut found = false;
    otter_gc::RootStorage::mark(
        crate::gc_trace::HeapRoots::of(interp.gc_heap()),
        &mut |edge| {
            found |= Some(edge) == otter_gc::GcEdge::from_gc(thrown);
        },
    );

    assert!(found, "pending uncaught throw must be part of the root set");
}

#[test]
fn turn_values_relocate_without_an_interpreter_or_external_source() {
    use crate::gc_trace::HeapRoots;
    let mut heap = otter_gc::GcHeap::new().unwrap();
    heap.set_gc_stress(0, false);
    let subject = crate::JsString::from_str("owned across collection", &mut heap).unwrap();
    let value = crate::Value::string(subject);
    let before = value.as_raw_gc().unwrap();
    let turn = &mut heap.isolate_roots_mut::<HeapRoots>().turn;
    turn.thrown = Some(value);
    turn.async_context = value;
    turn.anchors.push(value);
    assert!(!heap.has_extra_roots());
    heap.collect_minor_with_roots(&mut |_| {}).unwrap();
    let turn = &HeapRoots::of(&heap).turn;
    let moved = turn.thrown.unwrap();
    assert_ne!(moved.as_raw_gc().unwrap(), before);
    assert_eq!(turn.async_context, moved);
    assert_eq!(turn.anchors, [moved]);
    assert_eq!(
        moved.as_string(&heap).unwrap().to_lossy_string(&heap),
        "owned across collection"
    );
}

#[test]
fn throw_context_and_regexp_subject_follow_young_string() {
    let mut vm = Interpreter::new().unwrap();
    let subject = crate::JsString::from_str("relocated subject", vm.gc_heap_mut()).unwrap();
    let value = crate::Value::string(subject);
    let before = value.as_raw_gc().unwrap();
    vm.set_pending_uncaught_throw(value);
    vm.set_async_context(value);
    let anchor = vm.push_iteration_anchor(value) - 1;
    vm.cached_roots_mut().realm.regexp_legacy.set_input(value);
    assert!(!vm.gc_heap.has_extra_roots());
    vm.gc_heap.collect_minor(otter_gc::EmptyRoots).unwrap();

    let moved = vm.take_pending_uncaught_throw().unwrap();
    assert_ne!(before, moved.as_raw_gc().unwrap());
    assert_eq!(vm.async_context(), moved);
    assert_eq!(vm.iteration_anchor(anchor), moved);
    vm.pop_iteration_anchors_to(anchor);
    assert_eq!(vm.cached_roots().realm.regexp_legacy.input(), Some(moved));
    assert_eq!(
        moved
            .as_string(vm.gc_heap())
            .unwrap()
            .to_lossy_string(vm.gc_heap()),
        "relocated subject"
    );
    assert!(vm.take_pending_uncaught_throw().is_none());
}

#[test]
fn upvalue_cell_root_survives_force_gc() {
    use crate::{
        UPVALUE_CELL_TYPE_TAG, UpvalueCellBody, Value, alloc_upvalue, read_upvalue, store_upvalue,
    };
    use otter_gc::SafeTraceable;

    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    // Allocate a fresh upvalue cell carrying a primitive payload. The cell is
    // rooted only via the local handle here. After we drop the handle and force
    // a full GC, the body should be reclaimed because no walker root reaches it.
    let baseline =
        interp.gc_heap_mut().gc_stats().by_type[UPVALUE_CELL_TYPE_TAG as usize].live_bytes;
    let cell = alloc_upvalue(interp.gc_heap_mut(), Value::number_i32(42)).expect("alloc_upvalue");
    let stats_with_cell =
        interp.gc_heap_mut().gc_stats().by_type[UPVALUE_CELL_TYPE_TAG as usize].live_bytes;
    assert!(
        stats_with_cell > baseline,
        "alloc_upvalue must bump per-tag live bytes"
    );

    // Read + write through the safe API while the cell is
    // rooted by `cell`.
    let v = read_upvalue(interp.gc_heap(), cell);
    assert!(v.is_number());
    store_upvalue(interp.gc_heap_mut(), cell, Value::boolean(true));
    assert_eq!(
        read_upvalue(interp.gc_heap(), cell).as_boolean(),
        Some(true)
    );

    // Drop the handle and force GC. `cell` is `Copy` (a 4-byte
    // compressed offset); explicit `let _ = cell` documents
    // intent to release the reference.
    let _ = cell;
    interp.force_gc().expect("force GC");
    let after = interp.gc_heap_mut().gc_stats().by_type[UPVALUE_CELL_TYPE_TAG as usize].live_bytes;
    assert_eq!(
        after,
        baseline,
        "upvalue cell should be reclaimed once unrooted (UpvalueCellBody TYPE_TAG = {})",
        <UpvalueCellBody as SafeTraceable>::TYPE_TAG
    );
}

/// A context chain reached from a root keeps its slot values, parent, and eval
/// extension alive across a full collection; once unrooted it is reclaimed.
#[test]
fn context_root_survives_force_gc() {
    use crate::context::{self, CONTEXT_BODY_TYPE_TAG, ContextShape};
    use crate::{Value, eval_env};

    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    interp.force_gc().expect("settle bootstrap garbage");
    let baseline =
        interp.gc_heap_mut().gc_stats().by_type[CONTEXT_BODY_TYPE_TAG as usize].live_bytes;
    let shape = |slot_count| ContextShape {
        scope_function_id: 0,
        scope_index: 0,
        slot_count,
        has_extension: true,
    };
    let outer = context::alloc_context_with_roots(
        interp.gc_heap_mut(),
        shape(1),
        Value::undefined(),
        |_| false,
        &mut |_| {},
    )
    .expect("outer context");
    let payload = interp.alloc_bare_object().expect("slot payload");
    assert!(context::write_slot(
        interp.gc_heap_mut(),
        outer,
        0,
        Value::object(payload)
    ));
    let extension =
        eval_env::alloc_extension_with_roots(interp.gc_heap_mut(), &mut |_| {}).expect("extension");
    eval_env::extension_set_or_insert(interp.gc_heap_mut(), extension, "e", Value::number_i32(3));
    context::set_extension(interp.gc_heap_mut(), outer, extension);
    let inner = context::alloc_context_with_roots(
        interp.gc_heap_mut(),
        shape(0),
        Value::context(outer),
        |_| false,
        &mut |_| {},
    )
    .expect("inner context");
    let root = interp.persistent_root_insert(Value::context(inner));

    interp.force_gc().expect("force GC");
    let inner = interp
        .persistent_root_get(root)
        .and_then(Value::as_context)
        .expect("rooted inner context");
    let outer = context::parent(interp.gc_heap(), inner).expect("parent survives");
    let held = context::read_slot(interp.gc_heap(), outer, 0)
        .and_then(Value::as_object)
        .expect("slot value survives");
    assert_eq!(
        interp.gc_heap().debug_header_tag(held),
        Some(crate::object::OBJECT_BODY_TYPE_TAG)
    );
    let extension = context::extension(interp.gc_heap(), outer).expect("extension survives");
    assert_eq!(
        eval_env::extension_get(interp.gc_heap(), extension, "e"),
        Some(Value::number_i32(3))
    );

    interp.persistent_root_remove(root);
    interp.force_gc().expect("force GC");
    let after = interp.gc_heap_mut().gc_stats().by_type[CONTEXT_BODY_TYPE_TAG as usize].live_bytes;
    assert_eq!(after, baseline, "an unrooted context chain is reclaimed");
}

/// Globals act as a strong root: an object stamped onto
/// `globalThis` survives a forced full GC even after every
/// host-side handle is dropped.
///
/// Spec: <https://tc39.es/ecma262/#sec-global-object>
/// Walker root source: GC architecture plan §4.2.
#[test]
fn globals_keep_object_alive() {
    use crate::object::OBJECT_BODY_TYPE_TAG;

    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");

    // Allocate a fresh object and stash it on globalThis under
    // a unique key. From this point the only path to the body
    // is through globalThis → property slot → ObjectBody.
    let baseline =
        interp.gc_heap_mut().gc_stats().by_type[OBJECT_BODY_TYPE_TAG as usize].live_bytes;
    let stashed =
        crate::test_support::alloc_old_object(interp.gc_heap_mut()).expect("alloc_object");
    let mut global = interp.global_this();
    assert!(
        crate::object::define_own_property_in_place(
            &mut global,
            interp.gc_heap_mut(),
            "__gc_roots_test_stash",
            crate::object::PropertyDescriptor::data(
                crate::Value::object(stashed),
                true,
                true,
                true
            )
        )
        .expect("fixture property allocation")
    );
    let after_alloc =
        interp.gc_heap_mut().gc_stats().by_type[OBJECT_BODY_TYPE_TAG as usize].live_bytes;
    assert!(
        after_alloc > baseline,
        "alloc_object + set must bump live_bytes (baseline={baseline}, after={after_alloc})"
    );

    // Drop the local handle. `JsObject` is `Copy` (compressed
    // offset); `let _ = stashed` documents intent — the only
    // remaining root is globalThis itself.
    let _ = stashed;

    // The global root keeps the object alive. Its body walks property
    // values, the global's property must still resolve.
    interp.force_gc().expect("force GC");
    let resolved = crate::object::get(global, interp.gc_heap(), "__gc_roots_test_stash")
        .expect("globalThis property survives force_gc");
    assert!(
        resolved.is_object(),
        "expected Value::Object after force_gc, got {resolved:?}"
    );
}

#[test]
fn module_aliases_follow_relocation_while_realm_is_parked() {
    let mut vm = Interpreter::new().unwrap();
    let realm = vm.create_host_realm().unwrap();
    let url = std::sync::Arc::<str>::from("file:///parked.mjs");
    vm.with_handle_scope(|vm, scope| {
        let object = vm.alloc_bare_object().unwrap();
        let before = object.offset();
        let observer = vm.scoped_value(scope, crate::Value::object(object));
        vm.register_module_env(url.clone(), object);
        vm.cache_host_module_env(url.clone(), object);
        let record = vm.module_record_mut(&url).unwrap();
        record.evaluation_error =
            Some(crate::gc_trace::RootCell::new(crate::Value::object(object)));
        vm.with_host_realm(realm, |vm| {
            assert!(vm.module_env(&url).is_none());
            vm.collect_minor_tracing_runtime_roots();
            Ok(())
        })
        .unwrap();
        let moved = vm.escape_scoped(observer).as_object().unwrap();
        assert_ne!(before, moved.offset());
        assert_eq!(vm.module_env(&url), Some(moved));
        assert_eq!(vm.host_module_env_cached(&url), Some(moved));
        assert_eq!(vm.module_record(&url).unwrap().import_meta.get(), moved);
        assert_eq!(
            vm.module_record(&url).unwrap().error(),
            Some(crate::Value::object(moved))
        );
    });
}

/// Module-environment registry acts as a strong root: an
/// object stamped onto a registered module env survives a
/// forced full GC even after every host-side handle is dropped.
///
/// Spec: <https://tc39.es/ecma262/#sec-module-environment-records>
/// Walker root source: GC architecture plan §4.2.
#[test]
fn module_env_keeps_object_alive() {
    use crate::object::OBJECT_BODY_TYPE_TAG;

    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");

    // Register a fresh empty `module_env` object under a
    // synthetic URL. Then stash a property on it whose value
    // is a freshly-allocated object. The body of the stashed
    // object is now reachable only through:
    //   module_environments[url] → module_env → property slot.
    let baseline =
        interp.gc_heap_mut().gc_stats().by_type[OBJECT_BODY_TYPE_TAG as usize].live_bytes;
    let mut module_env =
        crate::test_support::alloc_old_object(interp.gc_heap_mut()).expect("alloc_object");
    let url: std::sync::Arc<str> = std::sync::Arc::from("file:///gc_roots_test.js");
    interp.register_module_env(std::sync::Arc::clone(&url), module_env);

    let stashed =
        crate::test_support::alloc_old_object(interp.gc_heap_mut()).expect("alloc_object");
    assert!(
        crate::object::define_own_property_in_place(
            &mut module_env,
            interp.gc_heap_mut(),
            "stash",
            crate::object::PropertyDescriptor::data(
                crate::Value::object(stashed),
                true,
                true,
                true
            )
        )
        .expect("fixture property allocation")
    );
    let after_alloc =
        interp.gc_heap_mut().gc_stats().by_type[OBJECT_BODY_TYPE_TAG as usize].live_bytes;
    assert!(
        after_alloc > baseline,
        "alloc_object + set must bump live_bytes (baseline={baseline}, after={after_alloc})"
    );

    let _ = stashed;
    interp.force_gc().expect("force GC");
    let env_handle = interp
        .module_env(&url)
        .expect("module env still registered");
    let resolved = crate::object::get(env_handle, interp.gc_heap(), "stash")
        .expect("module-env property survives force_gc");
    assert!(
        resolved.is_object(),
        "expected Value::Object after force_gc, got {resolved:?}"
    );
}

#[test]
fn error_class_registry_prototypes_survive_force_gc() {
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    interp.force_gc().expect("force GC");

    let registry = interp.error_classes_clone();
    let proto = registry.prototype(crate::ErrorKind::TypeError);
    let name = crate::object::get(proto, interp.gc_heap(), "name")
        .expect("TypeError.prototype.name survives force_gc");

    if let Some(s) = name.as_string(interp.gc_heap()) {
        assert_eq!(s.to_lossy_string(interp.gc_heap()), "TypeError");
    } else {
        panic!("expected TypeError.prototype.name string, got {name:?}");
    }
}

#[test]
fn array_element_root_survives_force_gc() {
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let arr = crate::test_support::alloc_old_array(interp.gc_heap_mut()).expect("alloc array");
    crate::array::push(arr, interp.gc_heap_mut(), crate::Value::boolean(true))
        .expect("push element");
    let mut global_this = interp.global_this();
    assert!(
        crate::object::define_own_property_in_place(
            &mut global_this,
            interp.gc_heap_mut(),
            "__array_root",
            crate::object::PropertyDescriptor::data(crate::Value::array(arr), true, true, true)
        )
        .expect("fixture property allocation")
    );

    let _ = arr;
    interp.force_gc().expect("force GC");

    let rooted = crate::object::get(global_this, interp.gc_heap(), "__array_root")
        .expect("array root survives force_gc");
    if let Some(array) = rooted.as_array() {
        assert_eq!(
            crate::array::get(array, interp.gc_heap(), 0),
            crate::Value::boolean(true)
        );
    } else {
        panic!("expected Value::Array after force_gc, got {rooted:?}");
    }
}

#[test]
fn packed_array_widening_traces_new_object_element() {
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let arr = crate::test_support::alloc_old_array(interp.gc_heap_mut()).expect("alloc array");
    crate::array::push(arr, interp.gc_heap_mut(), crate::Value::number_i32(1))
        .expect("push numeric element");
    assert_eq!(
        crate::array::dense_element_kind(arr, interp.gc_heap()),
        crate::array::DenseElementKind::PackedInt32
    );

    let mut global_this = interp.global_this();
    assert!(
        crate::object::define_own_property_in_place(
            &mut global_this,
            interp.gc_heap_mut(),
            "__packed_array_root",
            crate::object::PropertyDescriptor::data(crate::Value::array(arr), true, true, true)
        )
        .expect("fixture property allocation")
    );
    let object = crate::object::alloc_fixture_object_with_roots(interp.gc_heap_mut(), &mut |_| {})
        .expect("alloc object");
    crate::array::set(arr, interp.gc_heap_mut(), 0, crate::Value::object(object))
        .expect("widen packed array");
    assert_eq!(
        crate::array::dense_element_kind(arr, interp.gc_heap()),
        crate::array::DenseElementKind::Tagged
    );

    let _ = (arr, object);
    interp.force_gc().expect("force GC");
    let rooted = crate::object::get(global_this, interp.gc_heap(), "__packed_array_root")
        .and_then(crate::Value::as_array)
        .expect("array root survives force_gc");
    assert!(
        crate::array::get(rooted, interp.gc_heap(), 0).is_object(),
        "numeric-to-tagged publication and slab barrier must retain the object"
    );
}

#[test]
fn map_entry_root_survives_force_gc() {
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let map = crate::collections::alloc_map(interp.gc_heap_mut()).expect("alloc map");
    let stashed =
        crate::test_support::alloc_old_object(interp.gc_heap_mut()).expect("alloc object");
    let key = crate::Value::number_i32(7);
    crate::collections::map_set(
        map,
        interp.gc_heap_mut(),
        key,
        crate::Value::object(stashed),
    )
    .expect("map set");

    let mut global_this = interp.global_this();
    assert!(
        crate::object::define_own_property_in_place(
            &mut global_this,
            interp.gc_heap_mut(),
            "__map_root",
            crate::object::PropertyDescriptor::data(crate::Value::map(map), true, true, true)
        )
        .expect("fixture property allocation")
    );

    let _ = map;
    let _ = stashed;
    interp.force_gc().expect("force GC");

    let rooted = crate::object::get(global_this, interp.gc_heap(), "__map_root")
        .expect("map root survives force_gc");
    if let Some(rooted_map) = rooted.as_map() {
        let value = crate::collections::map_get(rooted_map, interp.gc_heap(), &key)
            .expect("map entry survives force_gc");
        assert!(value.is_object());
    } else {
        panic!("expected Value::Map after force_gc, got {rooted:?}");
    }
}

#[test]
fn weak_collections_root_survives_force_gc() {
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let map = crate::collections::alloc_weak_map(interp.gc_heap_mut()).expect("alloc WeakMap");
    let set = crate::collections::alloc_weak_set(interp.gc_heap_mut()).expect("alloc WeakSet");
    let key = crate::test_support::alloc_old_object(interp.gc_heap_mut()).expect("alloc key");
    let value = crate::test_support::alloc_old_object(interp.gc_heap_mut()).expect("alloc value");

    crate::collections::weak_map_set(
        map,
        interp.gc_heap_mut(),
        crate::Value::object(key),
        crate::Value::object(value),
    )
    .expect("weak map set");
    crate::collections::weak_set_add(set, interp.gc_heap_mut(), crate::Value::object(key))
        .expect("weak set add");

    let mut global_this = interp.global_this();
    assert!(
        crate::object::define_own_property_in_place(
            &mut global_this,
            interp.gc_heap_mut(),
            "__weak_map_root",
            crate::object::PropertyDescriptor::data(crate::Value::weak_map(map), true, true, true)
        )
        .expect("fixture property allocation")
    );
    assert!(
        crate::object::define_own_property_in_place(
            &mut global_this,
            interp.gc_heap_mut(),
            "__weak_set_root",
            crate::object::PropertyDescriptor::data(crate::Value::weak_set(set), true, true, true)
        )
        .expect("fixture property allocation")
    );
    assert!(
        crate::object::define_own_property_in_place(
            &mut global_this,
            interp.gc_heap_mut(),
            "__weak_key_root",
            crate::object::PropertyDescriptor::data(crate::Value::object(key), true, true, true)
        )
        .expect("fixture property allocation")
    );

    let _ = map;
    let _ = set;
    let _ = key;
    let _ = value;
    interp.force_gc().expect("force GC");

    let rooted_key = crate::object::get(global_this, interp.gc_heap(), "__weak_key_root")
        .expect("weak key root survives force_gc");
    let rooted_map = crate::object::get(global_this, interp.gc_heap(), "__weak_map_root")
        .expect("weak map root survives force_gc");
    let rooted_set = crate::object::get(global_this, interp.gc_heap(), "__weak_set_root")
        .expect("weak set root survives force_gc");

    match (rooted_map.as_weak_map(), rooted_set.as_weak_set()) {
        (Some(map), Some(set)) => {
            assert!(
                crate::collections::weak_map_has(map, interp.gc_heap_mut(), &rooted_key)
                    .expect("weak map has")
            );
            assert!(
                crate::collections::weak_set_has(set, interp.gc_heap_mut(), &rooted_key)
                    .expect("weak set has")
            );
        }
        _ => panic!(
            "expected WeakMap/WeakSet after force_gc, got {:?} / {:?}",
            rooted_map, rooted_set
        ),
    }
}

/// Promise bodies are strong GC objects: a promise rooted through
/// `globalThis` keeps its settlement value alive across a forced
/// collection after the transient host handles are gone.
#[test]
fn promise_resolution_root_survives_force_gc() {
    use crate::promise::PromiseState;

    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");

    let promise = crate::JsPromiseHandle::pending(interp.gc_heap_mut()).expect("promise");
    let object = crate::test_support::alloc_old_object(interp.gc_heap_mut()).expect("object");
    promise.fulfill(interp.gc_heap_mut(), crate::Value::object(object));

    let mut global_this = interp.global_this();
    assert!(
        crate::object::define_own_property_in_place(
            &mut global_this,
            interp.gc_heap_mut(),
            "__promise_root",
            crate::object::PropertyDescriptor::data(
                crate::Value::promise(promise),
                true,
                true,
                true
            )
        )
        .expect("fixture property allocation")
    );

    let _ = object;
    let _ = promise;
    interp.force_gc().expect("force GC");

    let rooted = crate::object::get(global_this, interp.gc_heap(), "__promise_root")
        .expect("promise root survives force_gc");
    let Some(promise) = rooted.as_promise() else {
        panic!("expected Value::Promise after force_gc, got {rooted:?}");
    };
    match promise.state(interp.gc_heap()) {
        PromiseState::Fulfilled(v) if v.is_object() => {}
        other => panic!("expected fulfilled object promise after force_gc, got {other:?}"),
    }
}

/// Queued microtasks are runtime roots. Their callee, receiver,
/// arguments, result capability, and async-resume frame payloads
/// must be traced while the job is pending.
#[test]
fn microtask_payload_root_survives_force_gc() {
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");

    let object = crate::test_support::alloc_old_object(interp.gc_heap_mut()).expect("object");
    interp.microtasks_mut().enqueue(crate::Microtask {
        callee: crate::Value::undefined(),
        this_value: crate::Value::undefined(),
        args: smallvec::smallvec![crate::Value::object(object)],
        context: None,
        realm_id: 0,
        result_capability: None,
        async_context: crate::Value::undefined(),
        kind: crate::MicrotaskKind::Call,
    });

    let _ = object;
    interp.force_gc().expect("force GC");

    let _ = interp
        .microtasks_mut()
        .begin_drain()
        .expect("outer drain batch");
    let task = interp
        .microtasks_mut()
        .next_in_flight()
        .expect("queued task");
    assert!(
        task.args.first().is_some_and(|v| v.is_object()),
        "microtask payload remains observable after force_gc"
    );
    interp.microtasks_mut().end_drain();
}

#[test]
fn pending_and_in_flight_jobs_forward_every_alias() {
    use crate::{Microtask, MicrotaskKind, PromiseCapability, Value};

    let mut vm = Interpreter::new().unwrap();
    let object = vm.alloc_bare_object().unwrap();
    let before = object.offset();
    let value = Value::object(object);
    let task = || Microtask {
        callee: value,
        this_value: value,
        args: smallvec::smallvec![value; 6],
        context: None,
        realm_id: 0,
        result_capability: Some(PromiseCapability {
            promise: value,
            resolve: value,
            reject: value,
        }),
        async_context: value,
        kind: MicrotaskKind::Call,
    };
    vm.microtasks_mut().enqueue(task());
    assert_eq!(vm.microtasks_mut().begin_drain(), Some(1));
    vm.microtasks_mut().enqueue(task());
    assert!(!vm.gc_heap.has_extra_roots());
    vm.gc_heap.collect_minor(otter_gc::EmptyRoots).unwrap();

    let queue = vm.microtasks_mut();
    let first = queue.next_in_flight().unwrap();
    let moved = first.this_value;
    assert_ne!(before, moved.as_object().unwrap().offset());
    queue.end_drain();
    assert_eq!(queue.begin_drain(), Some(1));
    let second = queue.next_in_flight().unwrap();
    queue.end_drain();
    for job in [first, second] {
        let capability = job.result_capability.unwrap();
        for alias in [
            job.callee,
            job.this_value,
            job.async_context,
            capability.promise,
            capability.resolve,
            capability.reject,
        ] {
            assert_eq!(alias.as_raw_gc(), moved.as_raw_gc());
        }
        assert!(
            job.args
                .iter()
                .all(|arg| arg.as_raw_gc() == moved.as_raw_gc())
        );
    }
}

#[test]
fn parked_frame_keeps_alive() {
    use crate::Value;
    use crate::generator::PARKED_FRAME_BODY_TYPE_TAG;
    use otter_bytecode::Function;

    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    interp.force_gc().expect("force GC");
    let baseline =
        interp.gc_heap_mut().gc_stats().by_type[PARKED_FRAME_BODY_TYPE_TAG as usize].live_bytes;

    let function = Function {
        id: 0,
        name: "gc-roots-parked-frame".into(),
        locals: 1,
        scratch: 1,
        ..Function::default()
    };
    let mut frame = interp.test_frame_for_function(&function).expect("frame");
    let object = crate::test_support::alloc_old_object(interp.gc_heap_mut()).expect("object");
    frame.registers.set(0, Value::object(object)).unwrap();

    let frame = interp.park_active_frame(&frame);
    let parked = crate::generator::alloc_parked_frame(interp.gc_heap_mut(), frame, None)
        .expect("parked frame");
    let promise = crate::JsPromiseHandle::pending(interp.gc_heap_mut()).expect("promise");
    promise.perform_async_resume_then(interp.gc_heap_mut(), parked, 0, None, Value::undefined(), 0);

    let mut global_this = interp.global_this();
    assert!(
        crate::object::define_own_property_in_place(
            &mut global_this,
            interp.gc_heap_mut(),
            "__parked_frame_promise_root",
            crate::object::PropertyDescriptor::data(Value::promise(promise), true, true, true)
        )
        .expect("fixture property allocation")
    );

    let _ = object;
    let _ = parked;
    let _ = promise;
    interp.force_gc().expect("force GC");

    let after =
        interp.gc_heap_mut().gc_stats().by_type[PARKED_FRAME_BODY_TYPE_TAG as usize].live_bytes;
    assert!(
        after > baseline,
        "pending async reaction must retain its parked frame"
    );
}

#[test]
fn global_and_function_cells_follow_the_same_young_object() {
    use crate::{Value, gc_trace::RootCell};

    let mut vm = Interpreter::new().unwrap();
    vm.with_handle_scope(|vm, scope| {
        let saved = vm.scoped_value(scope, Value::object(vm.global_this()));
        let object = vm.alloc_bare_object().unwrap();
        let before = object.offset();
        let value = Value::object(object);
        vm.cached_roots().realm.global_this.set(object);
        let address = vm.jit_global_this_offset_addr();
        let id = u32::MAX;
        vm.cached_roots_mut()
            .function_user_props
            .insert(id, RootCell::new(object));
        vm.cached_roots_mut()
            .function_prototype_overrides
            .insert(id, RootCell::new(value));
        vm.cached_roots_mut()
            .function_prototype_slots
            .insert(id, (RootCell::new(value), false));
        vm.collect_minor_tracing_runtime_roots();

        let moved = vm.global_this();
        assert_ne!(before, moved.offset());
        assert!(!moved.is_null());
        assert_eq!(address, vm.jit_global_this_offset_addr());
        assert_eq!(
            address,
            vm.cached_roots()
                .realm
                .global_this
                .as_mut_ptr()
                .cast_const()
                .cast()
        );
        assert_eq!(vm.cached_roots().function_user_props[&id].get(), moved);
        assert_eq!(
            vm.cached_roots().function_prototype_overrides[&id].get(),
            Value::object(moved)
        );
        let (slot, writable) = &vm.cached_roots().function_prototype_slots[&id];
        assert_eq!(slot.get(), Value::object(moved));
        assert!(!writable);
        vm.cached_roots()
            .realm
            .global_this
            .set(vm.escape_scoped(saved).as_object().unwrap());
    });
}

#[test]
fn active_lexicals_survive_without_interpreter_publication_or_load_cache() {
    use crate::{Value, gc_trace::RootCell, upvalue::UpvalueCellBody};

    let mut vm = Interpreter::new().unwrap();
    vm.gc_heap.set_tenure_all(false);
    let cell = vm
        .gc_heap
        .alloc(UpvalueCellBody {
            value: Value::number_i32(73),
        })
        .unwrap();
    let before = cell.offset();
    vm.global_lexicals_mut()
        .insert("uncached".into(), (RootCell::new(cell), false));
    assert!(!vm.gc_heap.has_extra_roots());
    vm.gc_heap.collect_minor(otter_gc::EmptyRoots).unwrap();

    let moved = vm.global_lexicals()["uncached"].0.get();
    assert_ne!(moved.offset(), before);
    assert_eq!(
        vm.compile_shared.try_global_lexical("uncached"),
        Ok(Some((moved, false)))
    );
    assert_eq!(
        crate::read_upvalue(&vm.gc_heap, moved),
        Value::number_i32(73)
    );
}

#[test]
fn lexical_record_and_load_cache_follow_active_and_parked_relocation() {
    use crate::{Value, gc_trace::RootCell, upvalue::UpvalueCellBody};

    let mut vm = Interpreter::new().unwrap();
    let realm = vm.create_host_realm().unwrap();
    vm.gc_heap.set_tenure_all(false);
    vm.bump_global_lexical_epoch();
    let epoch_address = vm.jit_global_lexical_epoch_addr();
    let epoch = vm.global_lexical_epoch();
    for parked in [false, true] {
        // Production bindings start tenured. Allocate in the nursery here
        // to ensure cached sites read the relocated binding in either realm.
        let cell = vm
            .gc_heap
            .alloc(UpvalueCellBody {
                value: Value::boolean(parked),
            })
            .unwrap();
        let before = cell.offset();
        let (ordinal, _) = vm
            .global_lexicals_mut()
            .insert_full("test".into(), (RootCell::new(cell), true));
        vm.cached_roots_mut()
            .realm
            .global_bindings
            .record_lexical((1, 0), ordinal);
        if parked {
            vm.with_host_realm(realm, |vm| {
                assert_eq!(vm.compile_shared.try_global_lexical("test"), Ok(None));
                assert_eq!(vm.jit_global_lexical_epoch_addr(), epoch_address);
                assert_eq!(vm.global_lexical_epoch(), 0);
                assert!(!vm.gc_heap.has_extra_roots());
                vm.gc_heap.collect_minor(otter_gc::EmptyRoots).unwrap();
                Ok(())
            })
            .unwrap();
        } else {
            assert!(!vm.gc_heap.has_extra_roots());
            vm.gc_heap.collect_minor(otter_gc::EmptyRoots).unwrap();
        }
        assert_eq!(vm.jit_global_lexical_epoch_addr(), epoch_address);
        assert_eq!(vm.global_lexical_epoch(), epoch);
        let (slot, is_const) = &vm.global_lexicals()["test"];
        let moved = slot.get();
        assert_ne!(before, moved.offset());
        assert!(*is_const);
        assert_eq!(
            vm.compile_shared.try_global_lexical("test"),
            Ok(Some((moved, true)))
        );
        assert_eq!(
            vm.probe_global_identifier(1, 0).ok(),
            Some(Value::boolean(parked))
        );
        assert_eq!(
            crate::read_upvalue(&vm.gc_heap, moved),
            Value::boolean(parked)
        );
    }
}

#[test]
fn generated_string_tables_retain_relocated_values_at_fixed_addresses() {
    use crate::Value;
    let mut vm = Interpreter::new().unwrap();
    let numbers = vm.jit_number_strings_addr();
    let types = vm.typeof_strings_for_trace().as_ptr();
    vm.with_handle_scope(|vm, scope| {
        for input in [Value::number_i32(517), Value::number_f64(1234.125)] {
            let string = vm.generated_number_string(input).unwrap();
            let before = string.handle().offset();
            let saved = vm.scoped_value(scope, Value::string(string));
            vm.collect_minor_tracing_runtime_roots();
            let moved = vm.escape_scoped(saved);
            assert_ne!(
                before,
                moved.as_string(vm.gc_heap()).unwrap().handle().offset()
            );
            assert_eq!(numbers, vm.jit_number_strings_addr());
            assert_eq!(
                Value::string(vm.generated_number_string(input).unwrap()),
                moved
            );
        }
        let kind = otter_bytecode::TypeOfKind::Number;
        let result = vm.typeof_string_value(kind).unwrap();
        let saved = vm.scoped_value(scope, result);
        vm.collect_minor_tracing_runtime_roots();
        assert_eq!(types, vm.typeof_strings_for_trace().as_ptr());
        assert_eq!(
            vm.typeof_string_value(kind).unwrap(),
            vm.escape_scoped(saved)
        );
    });
}

#[test]
fn sparse_number_cache_moves_without_interpreter_publication() {
    use crate::Value;
    let mut vm = Interpreter::new().unwrap();
    vm.gc_heap.set_gc_stress(0, false);
    let table = vm.jit_number_strings_addr();
    // One-character strings can come from the pinned unit table.
    let inputs = [
        Value::number_i32(15),
        Value::number_i32(1023),
        Value::number_f64(1.25),
    ];
    let offsets = inputs.map(|value| vm.generated_number_string(value).unwrap().handle().offset());
    assert!(!vm.gc_heap.has_extra_roots());
    vm.gc_heap.collect_minor(otter_gc::EmptyRoots).unwrap();
    assert_eq!(vm.jit_number_strings_addr(), table);
    for ((input, before), expected) in inputs.into_iter().zip(offsets).zip(["15", "1023", "1.25"]) {
        let cached = if let Some(i) = input.as_i32() {
            vm.number_strings().small(i as usize)
        } else {
            vm.number_strings().lookup(1.25_f64.to_bits())
        };
        let text = cached.as_string(vm.gc_heap()).unwrap();
        assert_ne!(text.handle().offset(), before, "{expected}");
        assert_eq!(text.to_lossy_string(vm.gc_heap()), expected);
        assert!(
            vm.number_strings_for_trace()
                .any(|slot| slot.get() == cached)
        );
    }
}

#[test]
fn parked_lexicals_move_without_interpreter_publication() {
    use crate::{Value, gc_trace::RootCell, upvalue::UpvalueCellBody};

    let mut vm = Interpreter::new().unwrap();
    vm.gc_heap.set_gc_stress(0, false);
    vm.gc_heap.set_tenure_all(true);
    let unused = vm.create_host_realm().unwrap();
    let first = vm.create_host_realm().unwrap();
    let second = vm.create_host_realm().unwrap();
    vm.gc_heap.set_tenure_all(false);
    vm.with_host_realm(first, |vm| {
        let cell = vm
            .gc_heap
            .alloc(UpvalueCellBody {
                value: Value::number_i32(73),
            })
            .unwrap();
        let before = cell.offset();
        vm.global_lexicals_mut()
            .insert("moving".into(), (RootCell::new(cell), false));
        vm.with_host_realm(second, |vm| {
            // A reentrant call can shift both return slots without disposing either.
            assert!(vm.dispose_host_realm(unused));
            assert!(!vm.dispose_host_realm(first));
            vm.with_host_realm(first, |vm| {
                assert!(!vm.dispose_host_realm(second));
                Ok(())
            })?;
            assert!(!vm.dispose_host_realm(first));
            assert!(!vm.gc_heap.has_extra_roots());
            vm.gc_heap.collect_minor(otter_gc::EmptyRoots).unwrap();
            Ok(())
        })?;
        let moved = vm.global_lexicals()["moving"].0.get();
        assert_ne!(moved.offset(), before);
        assert_eq!(
            crate::read_upvalue(&vm.gc_heap, moved),
            Value::number_i32(73)
        );
        Ok(())
    })
    .unwrap();
    assert_eq!(vm.active_host_realm_id(), 0);
    assert!(vm.dispose_host_realm(first));
    assert!(vm.dispose_host_realm(second));
}
