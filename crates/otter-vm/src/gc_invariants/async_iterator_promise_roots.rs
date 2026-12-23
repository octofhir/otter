//! Promise, iterator, generator, and microtask GC invariants.

use smallvec::smallvec;

use crate::generator::GENERATOR_BODY_TYPE_TAG;
use crate::promise::{JsPromise, PURE_PROMISE_BODY_TYPE_TAG};
use crate::test_support::{
    promise_fulfill_reaction_count, promise_fulfill_reaction_debug,
    promise_has_object_fulfill_capability,
};
use crate::{ITERATOR_STATE_TYPE_TAG, Interpreter, IteratorState, Value};
use otter_bytecode::Function;

fn empty_function() -> Function {
    Function {
        id: 0,
        name: "gc-test".to_string(),
        locals: 1,
        scratch: 1,
        ..Function::default()
    }
}

fn live_bytes(interp: &mut Interpreter, tag: u8) -> usize {
    interp.gc_heap_mut().gc_stats().by_type[tag as usize].live_bytes
}

#[test]
fn promise_reaction_graph_survives_force_gc_when_rooted() {
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");

    let promise = crate::JsPromiseHandle::pending(interp.gc_heap_mut()).expect("promise");
    let retained = crate::test_support::alloc_old_object(interp.gc_heap_mut()).expect("object");
    let capability = crate::PromiseCapability {
        promise: Value::object(retained),
        resolve: Value::undefined(),
        reject: Value::undefined(),
        context: None,
    };
    promise.perform_then_with_context(
        interp.gc_heap_mut(),
        None,
        None,
        capability,
        None,
        Value::undefined(),
        0,
        0,
    );

    let mut global = interp.global_this();
    interp
        .create_data_property(&mut global, "promise", Value::promise(promise))
        .expect("rooted promise property construction");
    let _ = retained;
    interp.force_gc().expect("force GC");

    let global = interp.global_this();
    let rooted = crate::object::get(global, interp.gc_heap(), "promise")
        .expect("promise root survives force_gc");
    let Some(promise) = rooted.as_promise() else {
        panic!("expected rooted promise after force_gc")
    };
    assert!(
        promise_has_object_fulfill_capability(promise, interp.gc_heap()),
        "rooted promise reaction capability must keep object live"
    );
}

#[test]
fn deep_promise_chain_is_reaped_when_unrooted() {
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    interp.force_gc().expect("force GC");
    let baseline = live_bytes(&mut interp, PURE_PROMISE_BODY_TYPE_TAG);

    let mut current = crate::JsPromiseHandle::pending(interp.gc_heap_mut()).expect("promise");
    for _ in 0..10_000 {
        let next = crate::JsPromiseHandle::pending(interp.gc_heap_mut()).expect("promise");
        let capability = crate::PromiseCapability {
            promise: Value::promise(next),
            resolve: Value::undefined(),
            reject: Value::undefined(),
            context: None,
        };
        current.perform_then_with_context(
            interp.gc_heap_mut(),
            None,
            None,
            capability,
            None,
            Value::undefined(),
            0,
            0,
        );
        current = next;
    }

    assert!(
        live_bytes(&mut interp, PURE_PROMISE_BODY_TYPE_TAG) > baseline,
        "promise chain setup must allocate pure promise bodies"
    );
    let _ = current;
    interp.force_gc().expect("force GC");
    assert_eq!(
        live_bytes(&mut interp, PURE_PROMISE_BODY_TYPE_TAG),
        baseline,
        "unrooted deep promise chain should be reclaimed"
    );
}

#[test]
fn pending_promise_microtask_payload_roots_until_drained() {
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let payload = crate::test_support::alloc_old_object(interp.gc_heap_mut()).expect("object");
    interp.microtasks_mut().enqueue(crate::Microtask {
        callee: Value::undefined(),
        this_value: Value::undefined(),
        args: smallvec![Value::object(payload)],
        context: None,
        realm_id: 0,
        result_capability: None,
        async_context: Value::undefined(),
        kind: crate::MicrotaskKind::Call,
    });

    let _ = payload;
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
        "pending microtask payload must root object"
    );
    interp.microtasks_mut().end_drain();
}

#[test]
fn iterator_state_holding_array_object_survives_force_gc() {
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let object = crate::test_support::alloc_old_object(interp.gc_heap_mut()).expect("object");
    let array =
        crate::test_support::array_from_elements_old(interp.gc_heap_mut(), [Value::object(object)])
            .expect("array");
    let iter = interp
        .gc_heap_mut()
        .alloc_old(crate::iterator_state::IteratorBody::new(
            IteratorState::Array {
                array,
                index: 0,
                origin: crate::BuiltinIteratorOrigin::Array,
            },
            None,
        ))
        .expect("iterator");
    let mut global = interp.global_this();
    interp
        .create_data_property(&mut global, "iter", Value::iterator(iter))
        .expect("rooted iter property construction");

    let _ = object;
    let _ = array;
    let _ = iter;
    interp.force_gc().expect("force GC");

    let global = interp.global_this();
    let rooted = crate::object::get(global, interp.gc_heap(), "iter").expect("iter");
    let Some(iter) = rooted.as_iterator() else {
        panic!("expected iterator root")
    };
    let array = interp.gc_heap().read_payload(iter, |state| match &**state {
        IteratorState::Array { array, .. } => *array,
        other => panic!("expected array iterator, got {other:?}"),
    });
    assert!(crate::array::get(array, interp.gc_heap(), 0).is_object());
}

#[test]
fn iterator_owns_prototype_and_bag_across_minor_and_full_gc() {
    let mut interp = Interpreter::new().expect("bootstrap");
    interp.with_handle_scope(|vm, scope| {
        let iter = vm
            .allocate_iterator_body(IteratorState::Exhausted { origin: None })
            .unwrap();
        let root = vm.scoped_value(scope, Value::iterator(iter));
        let proto = vm.alloc_bare_object().unwrap();
        vm.set_non_gc_exotic_prototype_override(
            &vm.escape_scoped(root),
            Some(Value::object(proto)),
        );
        let mut bag = vm
            .ensure_non_gc_exotic_user_props(&vm.escape_scoped(root))
            .unwrap()
            .unwrap();
        let proto = vm
            .non_gc_exotic_prototype_override(&vm.escape_scoped(root))
            .unwrap();
        vm.create_data_property(&mut bag, "link", proto).unwrap();
        vm.collect_minor_tracing_runtime_roots();
        vm.force_gc().unwrap();
        let owner = vm.escape_scoped(root);
        let proto = vm.non_gc_exotic_prototype_override(&owner).unwrap();
        assert!(proto.is_object());
        let bag = vm.non_gc_exotic_user_props(&owner).unwrap();
        assert_eq!(
            crate::object::get(bag, vm.gc_heap(), "link")
                .unwrap()
                .as_object(),
            proto.as_object()
        );
        vm.set_non_gc_exotic_prototype_override(&owner, Some(Value::null()));
        assert!(
            vm.non_gc_exotic_prototype_override(&owner)
                .unwrap()
                .is_null()
        );
    });
}

#[test]
fn iterator_prototypes_follow_the_creation_realm_after_collection() {
    use crate::BuiltinIteratorOrigin as Origin;

    let mut vm = Interpreter::new().unwrap();
    let realm = vm.create_host_realm().unwrap();
    vm.with_handle_scope(|vm, scope| {
        let mut records = Vec::new();
        for kind in [
            Origin::Array,
            Origin::Map,
            Origin::Set,
            Origin::String,
            Origin::RegExpString,
            Origin::Helper,
            Origin::WrapForValidIterator,
        ] {
            let state = || IteratorState::Exhausted { origin: Some(kind) };
            let iter = vm.allocate_iterator_body(state()).unwrap();
            let default = vm.scoped_value(scope, Value::iterator(iter));
            let (foreign, proto) = vm
                .with_host_realm(realm, |vm| {
                    let iter = vm.allocate_iterator_body(state())?;
                    let expected = vm.active_realm_iterator_prototype_for(kind).unwrap();
                    Ok((Value::iterator(iter), Value::object(expected)))
                })
                .unwrap();
            let foreign = vm.scoped_value(scope, foreign);
            let proto = vm.scoped_value(scope, proto);
            records.push((kind, default, foreign, proto));
        }
        vm.collect_minor_tracing_runtime_roots();
        vm.force_gc().unwrap();
        for (kind, default, foreign, proto) in records {
            let own = vm.active_realm_iterator_prototype_for(kind).unwrap();
            assert_ne!(Some(own), vm.escape_scoped(proto).as_object());
            let own = vm.scoped_value(scope, Value::object(own));
            let actual = vm.get_prototype_for_op(&vm.escape_scoped(foreign)).unwrap();
            assert_eq!(actual, vm.escape_scoped(proto));
            vm.with_host_realm(realm, |vm| {
                assert_eq!(
                    vm.active_realm_iterator_prototype_for(kind),
                    vm.escape_scoped(proto).as_object()
                );
                let actual = vm.get_prototype_for_op(&vm.escape_scoped(default))?;
                assert_eq!(actual, vm.escape_scoped(own));
                Ok(())
            })
            .unwrap();
        }
    });
}

#[test]
fn generator_and_parked_frame_roots_register_values() {
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let function = empty_function();
    let mut frame = interp.test_frame_for_function(&function).expect("frame");
    let object = crate::test_support::alloc_old_object(interp.gc_heap_mut()).expect("object");
    frame.registers.set(0, Value::object(object)).unwrap();
    let frame = interp.park_active_frame(&frame);
    let generator =
        crate::generator::JsGenerator::new(interp.gc_heap_mut(), frame).expect("generator");
    let mut global = interp.global_this();
    interp
        .create_data_property(&mut global, "generator", Value::generator(generator))
        .expect("rooted generator property construction");

    let _ = object;
    interp.force_gc().expect("force GC");
    let global = interp.global_this();
    let rooted = crate::object::get(global, interp.gc_heap(), "generator")
        .expect("generator root survives force_gc");
    let Some(generator) = rooted.as_generator() else {
        panic!("expected rooted generator after force_gc")
    };
    generator.with_body(interp.gc_heap(), |body| {
        let frame = body.frame.as_ref().expect("saved frame");
        assert!(frame.debug_register(0).is_some_and(Value::is_object));
    });

    let mut parked_frame = interp
        .test_frame_for_function(&function)
        .expect("parked frame");
    let parked_object =
        crate::test_support::alloc_old_object(interp.gc_heap_mut()).expect("object");
    parked_frame
        .registers
        .set(0, Value::object(parked_object))
        .unwrap();
    let parked_frame = interp.park_active_frame(&parked_frame);
    let parked = crate::generator::alloc_parked_frame(interp.gc_heap_mut(), parked_frame, None)
        .expect("park");
    let promise = crate::JsPromiseHandle::pending(interp.gc_heap_mut()).expect("promise");
    let capability = crate::PromiseCapability {
        promise: Value::undefined(),
        resolve: Value::undefined(),
        reject: Value::undefined(),
        context: None,
    };
    promise.perform_async_resume_then(
        interp.gc_heap_mut(),
        parked,
        0,
        capability,
        None,
        None,
        Value::undefined(),
        0,
    );
    let mut global = interp.global_this();
    interp
        .create_data_property(&mut global, "awaitPromise", Value::promise(promise))
        .expect("rooted awaitPromise property construction");

    let _ = parked_object;
    interp.force_gc().expect("force GC");
    let global = interp.global_this();
    let rooted = crate::object::get(global, interp.gc_heap(), "awaitPromise")
        .expect("await promise root survives force_gc");
    let Some(promise) = rooted.as_promise() else {
        panic!("expected rooted await promise after force_gc")
    };
    let reaction_count = promise_fulfill_reaction_count(promise, interp.gc_heap());
    assert!(
        reaction_count > 0,
        "pending await reaction must retain parked frame body; fulfill reaction count={}, handlers={:?}",
        reaction_count,
        promise_fulfill_reaction_debug(promise, interp.gc_heap())
    );
}

#[test]
fn promise_iterator_generator_cycles_reclaimed_when_unrooted() {
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    interp.force_gc().expect("force GC");
    let promise_baseline = live_bytes(&mut interp, PURE_PROMISE_BODY_TYPE_TAG);
    let iter_baseline = live_bytes(&mut interp, ITERATOR_STATE_TYPE_TAG);
    let gen_baseline = live_bytes(&mut interp, GENERATOR_BODY_TYPE_TAG);

    let promise = crate::JsPromiseHandle::pending(interp.gc_heap_mut()).expect("promise");
    promise.fulfill(interp.gc_heap_mut(), Value::promise(promise));

    let iter = interp
        .gc_heap_mut()
        .alloc_old(crate::iterator_state::IteratorBody::new(
            IteratorState::Exhausted { origin: None },
            None,
        ))
        .expect("iterator");
    interp.gc_heap_mut().with_payload(iter, |state| {
        **state = IteratorState::FlatMap {
            source: iter,
            mapper: Value::undefined(),
            inner: Some(iter),
            counter: 0,
            running: false,
        };
    });

    let function = empty_function();
    let frame = interp.test_frame_for_function(&function).expect("frame");
    let frame = interp.park_active_frame(&frame);
    let generator =
        crate::generator::JsGenerator::new(interp.gc_heap_mut(), frame).expect("generator");
    generator.install_owner_on_frame(interp.gc_heap_mut());

    let _ = promise;
    let _ = iter;
    let _ = generator;
    interp.force_gc().expect("force GC");

    assert_eq!(
        live_bytes(&mut interp, PURE_PROMISE_BODY_TYPE_TAG),
        promise_baseline
    );
    assert_eq!(
        live_bytes(&mut interp, ITERATOR_STATE_TYPE_TAG),
        iter_baseline
    );
    assert_eq!(
        live_bytes(&mut interp, GENERATOR_BODY_TYPE_TAG),
        gen_baseline
    );
}
