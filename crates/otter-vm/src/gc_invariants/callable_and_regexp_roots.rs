//! Bound/native function and RegExp GC invariants.
//!
//! # Contents
//! - Global roots keep distinct callable captures and RegExp bodies live.
//! - Unreachable cycles release their bodies.
//!
//! # Invariants
//! - Publish each fixture before building the next. Inspect only values
//!   reloaded from the global after the shared collection.
//!
//! # See also
//! - `root_enumeration` for other runtime roots.

#![forbid(unsafe_code)]

use crate::ValueWindow;
use crate::heap_read::{CurrentPayload as _, RootCurrent as _};
use smallvec::smallvec;

use crate::native_function::NATIVE_FUNCTION_BODY_TYPE_TAG;
use crate::object::OBJECT_BODY_TYPE_TAG;
use crate::regexp::REGEXP_BODY_TYPE_TAG;
use crate::test_support::native_function_captures;
use crate::{BOUND_FUNCTION_BODY_TYPE_TAG, Interpreter, Value, native_value_with_captures};

fn live_bytes(interp: &mut Interpreter, tag: u8) -> usize {
    interp.gc_heap_mut().gc_stats().by_type[tag as usize].live_bytes
}

#[test]
fn bound_native_and_regexp_roots_survive_collection() {
    fn publish(vm: &mut Interpreter, name: &str, value: Value) {
        let mut global = vm.global_this();
        assert!(
            crate::object::define_own_property_in_place(
                &mut global,
                vm.gc_heap_mut(),
                name,
                crate::object::PropertyDescriptor::data(value, true, true, true),
            )
            .expect("publish fixture")
        );
    }

    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let bound = {
        let interp = &mut interp;
        let scope = otter_gc::HandleScope::new(interp.gc_heap().handle_stack());
        let mut allocate = || {
            scope.local(
                crate::test_support::alloc_old_object(interp.gc_heap_mut()).expect("object"),
                interp.gc_heap(),
            )
        };
        let target = allocate();
        let bound_this = allocate();
        let arg = allocate();
        Value::bound_function(
            crate::test_support::alloc_bound_function(
                interp,
                Value::from_local(interp.gc_heap(), &target),
                Value::from_local(interp.gc_heap(), &bound_this),
                ValueWindow::from(&[
                    Value::from_local(interp.gc_heap(), &arg),
                    Value::boolean(true),
                ]),
            )
            .expect("bound function"),
        )
    };
    publish(&mut interp, "__gc_bound_function", bound);

    let captured = crate::test_support::alloc_old_object(interp.gc_heap_mut()).expect("capture");
    let native = native_value_with_captures(
        interp.gc_heap_mut(),
        "capture-root",
        smallvec![Value::object(captured)],
        |_, _, _| Ok(Value::undefined()),
    )
    .expect("native");
    publish(&mut interp, "__gc_native_function", native);

    let units: Vec<u16> = "ab+c".encode_utf16().collect();
    let re = crate::JsRegExp::compile(interp.gc_heap_mut(), &units, "gi").expect("regexp");

    publish(&mut interp, "__gc_regexp", Value::regexp(re));

    interp.force_gc().expect("force GC");
    let rooted = |key: &str| {
        crate::object::get(interp.global_this(), interp.gc_heap(), key).expect("fixture root")
    };
    let bound = rooted("__gc_bound_function")
        .as_bound_function()
        .expect("bound function");
    let heap = interp.gc_heap();
    heap.read_payload(bound.inner, |body| {
        assert!(body.target.is_object());
        assert!(body.bound_this.is_object());
        crate::value_slab::read(heap, body.bound_args, |args| {
            assert!(args.at(0).is_object());
            assert_eq!(args.at(1).as_boolean(), Some(true));
        });
    });

    let native = rooted("__gc_native_function")
        .as_native_function()
        .expect("native function");
    assert_eq!(native.name_string(interp.gc_heap()), "capture-root");
    let captures = native_function_captures(native, interp.gc_heap());
    assert!(
        captures.first().is_some_and(|v| v.is_object()),
        "rooted native function must trace explicit captures"
    );

    let re = rooted("__gc_regexp").as_regexp().expect("regexp");
    let haystack: Vec<u16> = "Abbbc".encode_utf16().collect();
    let matches = re
        .find_batch(
            interp.gc_heap(),
            crate::string::CodeUnits::Utf16(&haystack),
            0,
            usize::MAX,
            &interp.regex_search(),
        )
        .result
        .expect("within matcher budget");
    let m = matches.first().expect("match after force_gc");
    assert_eq!(m.range, 0..5);
}

#[test]
fn bound_native_and_regexp_unrooted_graphs_are_reclaimed() {
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    interp.force_gc().expect("force GC");
    let object_baseline = live_bytes(&mut interp, OBJECT_BODY_TYPE_TAG);
    let bound_baseline = live_bytes(&mut interp, BOUND_FUNCTION_BODY_TYPE_TAG);
    let native_baseline = live_bytes(&mut interp, NATIVE_FUNCTION_BODY_TYPE_TAG);
    let regexp_baseline = live_bytes(&mut interp, REGEXP_BODY_TYPE_TAG);

    let mut bound_object =
        crate::test_support::alloc_old_object(interp.gc_heap_mut()).expect("object");
    let bound = crate::test_support::alloc_bound_function(
        &mut interp,
        Value::object(bound_object),
        Value::object(bound_object),
        ValueWindow::from(&[Value::object(bound_object)]),
    )
    .expect("bound");
    assert!(
        crate::object::define_own_property_in_place(
            &mut bound_object,
            interp.gc_heap_mut(),
            "back",
            crate::object::PropertyDescriptor::data(Value::bound_function(bound), true, true, true)
        )
        .expect("fixture property allocation")
    );

    let mut native_object =
        crate::test_support::alloc_old_object(interp.gc_heap_mut()).expect("object");
    let native = native_value_with_captures(
        interp.gc_heap_mut(),
        "cycle-native",
        smallvec![Value::object(native_object)],
        |_, _, _| Ok(Value::undefined()),
    )
    .expect("native");
    assert!(
        crate::object::define_own_property_in_place(
            &mut native_object,
            interp.gc_heap_mut(),
            "back",
            crate::object::PropertyDescriptor::data(native, true, true, true)
        )
        .expect("fixture property allocation")
    );

    let re = crate::JsRegExp::compile(
        interp.gc_heap_mut(),
        &"z+".encode_utf16().collect::<Vec<_>>(),
        "",
    )
    .expect("regexp");
    let mut regexp_object =
        crate::test_support::alloc_old_object(interp.gc_heap_mut()).expect("object");
    assert!(
        crate::object::define_own_property_in_place(
            &mut regexp_object,
            interp.gc_heap_mut(),
            "regexp",
            crate::object::PropertyDescriptor::data(Value::regexp(re), true, true, true)
        )
        .expect("fixture property allocation")
    );

    let _ = bound_object;
    let _ = bound;
    let _ = native_object;
    let _ = regexp_object;
    let _ = re;
    interp.force_gc().expect("force GC");

    assert!(live_bytes(&mut interp, BOUND_FUNCTION_BODY_TYPE_TAG) <= bound_baseline);
    assert!(live_bytes(&mut interp, NATIVE_FUNCTION_BODY_TYPE_TAG) <= native_baseline);
    assert!(live_bytes(&mut interp, REGEXP_BODY_TYPE_TAG) <= regexp_baseline);
    assert!(
        live_bytes(&mut interp, OBJECT_BODY_TYPE_TAG) <= object_baseline,
        "unrooted object cycles involving callable/regexp bodies must be reclaimed"
    );
}
