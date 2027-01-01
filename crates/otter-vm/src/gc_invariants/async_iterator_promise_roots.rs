//! Promise, iterator, generator, and microtask GC invariants.

use crate::heap_read::CurrentMutation as _;
use crate::heap_read::CurrentPayload as _;

use crate::generator::GENERATOR_BODY_TYPE_TAG;
use crate::promise::PROMISE_BODY_TYPE_TAG;
use crate::test_support::promise_has_object_fulfill_capability;
use crate::{ITERATOR_STATE_TYPE_TAG, Interpreter, IteratorState, Value};
use otter_bytecode::Function;

fn empty_function() -> Function {
    Function {
        id: 0,
        name: "gc-test".into(),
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
    let baseline = live_bytes(&mut interp, PROMISE_BODY_TYPE_TAG);

    let mut current = crate::JsPromiseHandle::pending(interp.gc_heap_mut()).expect("promise");
    for _ in 0..10_000 {
        let next = crate::JsPromiseHandle::pending(interp.gc_heap_mut()).expect("promise");
        let capability = crate::PromiseCapability {
            promise: Value::promise(next),
            resolve: Value::undefined(),
            reject: Value::undefined(),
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
        live_bytes(&mut interp, PROMISE_BODY_TYPE_TAG) > baseline,
        "promise chain setup must allocate pure promise bodies"
    );
    let _ = current;
    interp.force_gc().expect("force GC");
    assert_eq!(
        live_bytes(&mut interp, PROMISE_BODY_TYPE_TAG),
        baseline,
        "unrooted deep promise chain should be reclaimed"
    );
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
            .allocate_iterator_body(IteratorState::exhausted(None))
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
            let state = || IteratorState::exhausted(Some(kind));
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
    let generator = crate::test_support::suspended_generator(&mut interp, frame, false);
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
        let crate::generator::GeneratorState::Suspended(state) = &body.state else {
            panic!("missing image")
        };
        assert!(state.frame.initial_registers[0].is_object());
    });
}

#[test]
fn promise_iterator_generator_cycles_reclaimed_when_unrooted() {
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    interp.force_gc().expect("force GC");
    let promise_baseline = live_bytes(&mut interp, PROMISE_BODY_TYPE_TAG);
    let iter_baseline = live_bytes(&mut interp, ITERATOR_STATE_TYPE_TAG);
    let gen_baseline = live_bytes(&mut interp, GENERATOR_BODY_TYPE_TAG);

    let promise = crate::JsPromiseHandle::pending(interp.gc_heap_mut()).expect("promise");
    promise.fulfill(interp.gc_heap_mut(), Value::promise(promise));

    let iter = interp
        .gc_heap_mut()
        .alloc_old(crate::iterator_state::IteratorBody::new(
            IteratorState::exhausted(None),
            None,
        ))
        .expect("iterator");
    interp
        .gc_heap_mut()
        .store_with(iter, iter, (), |state, iter, ()| {
            **state = IteratorState::FlatMap {
                source: iter,
                mapper: Value::undefined(),
                inner: iter,
                counter: 0,
                running: false,
            };
        });

    let function = empty_function();
    let frame = interp.test_frame_for_function(&function).expect("frame");
    let generator = crate::test_support::suspended_generator(&mut interp, frame, false);

    let _ = promise;
    let _ = iter;
    let _ = generator;
    interp.force_gc().expect("force GC");

    assert_eq!(
        live_bytes(&mut interp, PROMISE_BODY_TYPE_TAG),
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
