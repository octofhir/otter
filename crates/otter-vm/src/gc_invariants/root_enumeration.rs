//! Per-root coverage for the GC root walker
//! ([`crate::runtime_state::RuntimeState::trace_roots`]).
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
//! | global-lexical cell | unrooted cells are reclaimed |
//! | context | a rooted chain keeps its slots, parent, and extension alive; an unrooted one is reclaimed |
//! | global object | global properties keep values alive |
//! | array element | element slots trace values |
//! | map entry | key/value slots trace values |
//! | weak-map / weak-set | keys stay weak; live keys update values |
//! | weak-ref / finalization registry | targets stay weak; jobs keep held values |
//! | promise / iterator / generator | async state traces parked values |
//! | bound / native / regexp | callable metadata traces captured values |
//! | microtask queue | queued jobs trace argument values |
//! | symbol registry | out of scope while symbols stay leaf interned values |
//! | error-class registry | constructor/prototype registries are roots |
//!
//! # See also
//!
//! - GC architecture plan §4.2.

use crate::Interpreter;
use crate::ValueWindow;
use crate::runtime_state::RuntimeState;

/// Sanity check: the walker compiles and runs. A fresh interpreter
/// yields at least `globalThis`. The exact count is not load-bearing;
/// what matters is that the walker terminates and emits some roots.
#[test]
fn root_walker_runs_with_empty_state() {
    let interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let state = RuntimeState::new(&interp);
    let mut count = 0usize;
    state.trace_roots(otter_gc::RootSet::All, &mut |_slot| {
        count = count.wrapping_add(1);
    });
    assert!(
        count >= 1,
        "root walker must surface at least globalThis (got {count})"
    );
}

#[test]
fn pending_uncaught_throw_is_enumerated_as_a_root() {
    use otter_gc::raw::RawGc;

    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let thrown = crate::object::alloc_fixture_object_with_roots(interp.gc_heap_mut(), &mut |_| {})
        .expect("alloc object");
    interp.set_pending_uncaught_throw(crate::Value::object(thrown));

    let expected_slot = interp
        .pending_uncaught_throw
        .as_ref()
        .expect("pending throw")
        .as_mut_ptr()
        .cast::<RawGc>();
    let mut found = false;
    RuntimeState::new(&interp).trace_roots(otter_gc::RootSet::All, &mut |slot| {
        found |= slot == expected_slot;
    });

    assert!(found, "pending uncaught throw must be part of the root set");
}

#[test]
fn throw_completion_and_regexp_subject_follow_young_string() {
    let mut vm = Interpreter::new().unwrap();
    let subject = crate::JsString::from_str("relocated subject", vm.gc_heap_mut()).unwrap();
    let value = crate::Value::string(subject);
    let before = value.as_raw_gc().unwrap();
    vm.set_pending_uncaught_throw(value);
    vm.completed_activation_result = Some(crate::gc_trace::RootCell::new(value));
    vm.regexp_legacy.set_input(value);
    vm.collect_minor_tracing_runtime_roots();

    let moved = vm.take_pending_uncaught_throw().unwrap();
    assert_ne!(before, moved.as_raw_gc().unwrap());
    assert_eq!(vm.take_activation_result(), moved);
    assert_eq!(vm.regexp_legacy.input(), Some(moved));
    assert_eq!(
        moved
            .as_string(vm.gc_heap())
            .unwrap()
            .to_lossy_string(vm.gc_heap()),
        "relocated subject"
    );
    assert!(vm.take_pending_uncaught_throw().is_none());
    assert!(vm.take_activation_result().is_undefined());
}

#[test]
fn upvalue_cell_root_survives_force_gc() {
    use crate::{
        UPVALUE_CELL_TYPE_TAG, UpvalueCellBody, Value, alloc_upvalue, read_upvalue, store_upvalue,
    };
    use otter_gc::Traceable;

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
        <UpvalueCellBody as Traceable>::TYPE_TAG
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

    // Force GC. With `GcTrace for JsObject` emitting the slot
    // and `ObjectBody::trace_slots_safe` walking property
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
        let record = vm.module_record_mut(&url);
        record.import_meta = Some(crate::gc_trace::RootCell::new(object));
        record.status = crate::module_records::ModuleStatus::Evaluated;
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
        assert_eq!(
            vm.module_record(&url)
                .unwrap()
                .import_meta
                .as_ref()
                .unwrap()
                .get(),
            moved
        );
        assert_eq!(
            vm.module_evaluation_error(&url),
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
    use crate::promise::{JsPromise, PromiseState};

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
    use crate::{Microtask, MicrotaskKind, Value, microtask::MicrotaskCapability};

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
        result_capability: Some(MicrotaskCapability {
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
    vm.collect_minor_tracing_runtime_roots();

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
    use crate::generator::PARKED_FRAME_BODY_TYPE_TAG;
    use crate::{PromiseCapability, Value};
    use otter_bytecode::Function;

    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    interp.force_gc().expect("force GC");
    let baseline =
        interp.gc_heap_mut().gc_stats().by_type[PARKED_FRAME_BODY_TYPE_TAG as usize].live_bytes;

    let function = Function {
        id: 0,
        name: "gc-roots-parked-frame".to_string(),
        locals: 1,
        scratch: 1,
        ..Function::default()
    };
    let mut frame = interp.test_frame_for_function(&function).expect("frame");
    let object = crate::test_support::alloc_old_object(interp.gc_heap_mut()).expect("object");
    frame.registers[0] = Value::object(object);

    let frame = interp.park_active_frame(&frame);
    let parked = crate::generator::alloc_parked_frame(interp.gc_heap_mut(), frame, None)
        .expect("parked frame");
    let promise = crate::JsPromiseHandle::pending(interp.gc_heap_mut()).expect("promise");
    promise.perform_async_resume_then(
        interp.gc_heap_mut(),
        parked,
        0,
        PromiseCapability {
            promise: Value::undefined(),
            resolve: Value::undefined(),
            reject: Value::undefined(),
            context: None,
        },
        None,
        None,
        Value::undefined(),
        0,
    );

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
fn bound_function_root_survives_force_gc() {
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let target = crate::test_support::alloc_old_object(interp.gc_heap_mut()).expect("target");
    let bound_this = crate::test_support::alloc_old_object(interp.gc_heap_mut()).expect("this");
    let bound = crate::test_support::alloc_bound_function(
        &mut interp,
        crate::Value::object(target),
        crate::Value::object(bound_this),
        ValueWindow::from(&[crate::Value::boolean(true)]),
    )
    .expect("bound");
    let mut global_this = interp.global_this();
    assert!(
        crate::object::define_own_property_in_place(
            &mut global_this,
            interp.gc_heap_mut(),
            "__bound_root",
            crate::object::PropertyDescriptor::data(
                crate::Value::bound_function(bound),
                true,
                true,
                true
            )
        )
        .expect("fixture property allocation")
    );

    let _ = target;
    let _ = bound_this;
    let _ = bound;
    interp.force_gc().expect("force GC");

    let rooted = crate::object::get(global_this, interp.gc_heap(), "__bound_root")
        .expect("bound root survives force_gc");
    let Some(bound) = rooted.as_bound_function() else {
        panic!("expected Value::BoundFunction after force_gc, got {rooted:?}");
    };
    let (target, bound_this, args) = bound.parts(interp.gc_heap());
    assert!(target.is_object());
    assert!(bound_this.is_object());
    assert_eq!(args.first().and_then(|v| v.as_boolean()), Some(true));
}

#[test]
fn regexp_root_survives_force_gc() {
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let pattern: Vec<u16> = "a+".encode_utf16().collect();
    let re = crate::JsRegExp::compile(interp.gc_heap_mut(), &pattern, "g").expect("regexp");
    let mut global_this = interp.global_this();
    assert!(
        crate::object::define_own_property_in_place(
            &mut global_this,
            interp.gc_heap_mut(),
            "__regexp_root",
            crate::object::PropertyDescriptor::data(crate::Value::regexp(re), true, true, true)
        )
        .expect("fixture property allocation")
    );

    let _ = re;
    interp.force_gc().expect("force GC");

    let rooted = crate::object::get(global_this, interp.gc_heap(), "__regexp_root")
        .expect("regexp root survives force_gc");
    let Some(re) = rooted.as_regexp() else {
        panic!("expected Value::RegExp after force_gc, got {rooted:?}");
    };
    let text: Vec<u16> = "aaab".encode_utf16().collect();
    let matches = re
        .find_batch(
            interp.gc_heap(),
            crate::string::CodeUnits::Utf16(&text),
            0,
            usize::MAX,
            &interp.regex_search(),
        )
        .result
        .expect("within matcher budget");
    let first = matches
        .first()
        .expect("regexp remains executable after force_gc");
    assert_eq!(first.range, 0..3);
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
        vm.global_this.set(object);
        let address = vm.jit_global_this_offset_addr();
        let id = u32::MAX;
        vm.function_user_props.insert(id, RootCell::new(object));
        vm.function_prototype_overrides
            .insert(id, RootCell::new(value));
        vm.function_prototype_slots
            .insert(id, (RootCell::new(value), false));
        vm.collect_minor_tracing_runtime_roots();

        let moved = vm.global_this();
        assert_ne!(before, moved.offset());
        assert!(!moved.is_null());
        assert_eq!(address, vm.jit_global_this_offset_addr());
        assert_eq!(address, vm.global_this.as_mut_ptr().cast_const().cast());
        assert_eq!(vm.function_user_props[&id].get(), moved);
        assert_eq!(
            vm.function_prototype_overrides[&id].get(),
            Value::object(moved)
        );
        let (slot, writable) = &vm.function_prototype_slots[&id];
        assert_eq!(slot.get(), Value::object(moved));
        assert!(!writable);
        vm.global_this
            .set(vm.escape_scoped(saved).as_object().unwrap());
    });
}

#[test]
fn lexical_record_and_load_cache_follow_active_and_parked_relocation() {
    use crate::{Value, gc_trace::RootCell, upvalue::UpvalueCellBody};

    let mut vm = Interpreter::new().unwrap();
    let realm = vm.create_host_realm().unwrap();
    for parked in [false, true] {
        // Production bindings start tenured. Allocate in the nursery here
        // so neither the name table nor the load cache can skip relocation.
        let cell = vm
            .gc_heap
            .alloc(UpvalueCellBody {
                value: Value::boolean(parked),
            })
            .unwrap();
        let before = cell.offset();
        vm.global_lexicals_mut()
            .insert("test".into(), (RootCell::new(cell), true));
        vm.global_lexical_load_ic
            .insert((1, 0), RootCell::new(cell));
        if parked {
            vm.with_host_realm(realm, |vm| {
                assert!(!vm.global_lexicals().contains_key("test"));
                vm.collect_minor_tracing_runtime_roots();
                Ok(())
            })
            .unwrap();
        } else {
            vm.collect_minor_tracing_runtime_roots();
        }
        let (slot, is_const) = &vm.global_lexicals()["test"];
        let moved = slot.get();
        assert_ne!(before, moved.offset());
        assert!(*is_const);
        assert_eq!(vm.global_lexical_load_ic[&(1, 0)].get(), moved);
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
