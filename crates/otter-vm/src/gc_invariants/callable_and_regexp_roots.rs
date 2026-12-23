//! Bound/native function and RegExp GC invariants.

#![forbid(unsafe_code)]

use crate::ValueWindow;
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
fn bound_function_roots_target_this_and_args_when_rooted() {
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    interp.with_runtime_roots(|interp| {
        let bound = {
            let scope = otter_gc::HandleScope::new(interp.gc_heap().handle_stack());
            let mut allocate = || {
                scope.local(
                    crate::test_support::alloc_old_object(interp.gc_heap_mut()).expect("object"),
                )
            };
            let target = allocate();
            let bound_this = allocate();
            let arg = allocate();
            Value::bound_function(
                crate::test_support::alloc_bound_function(
                    interp,
                    Value::object(target.get()),
                    Value::object(bound_this.get()),
                    ValueWindow::from(&[Value::object(arg.get())]),
                )
                .expect("bound function"),
            )
        };
        let mut global = *interp.global_this();
        assert!(
            crate::object::define_own_property_in_place(
                &mut global,
                interp.gc_heap_mut(),
                "__gc_bound_function",
                crate::object::PropertyDescriptor::data(bound, true, true, true)
            )
            .expect("fixture property allocation")
        );

        interp.force_gc().expect("force GC");

        let rooted = crate::object::get(
            *interp.global_this(),
            interp.gc_heap(),
            "__gc_bound_function",
        )
        .expect("bound function survives");
        let Some(bound) = rooted.as_bound_function() else {
            panic!("expected bound function root");
        };
        let (target, bound_this, args) = bound.parts(interp.gc_heap());
        assert!(target.is_object());
        assert!(bound_this.is_object());
        assert!(args.first().is_some_and(|v| v.is_object()));
    })
}

#[test]
fn native_function_captures_root_gc_values_when_rooted() {
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    interp.with_runtime_roots(|interp| {
        let captured =
            crate::test_support::alloc_old_object(interp.gc_heap_mut()).expect("capture");
        let native = native_value_with_captures(
            interp.gc_heap_mut(),
            "capture-root",
            smallvec![Value::object(captured)],
            |_, _, _| Ok(Value::undefined()),
        )
        .expect("native");
        let mut global = *interp.global_this();
        assert!(
            crate::object::define_own_property_in_place(
                &mut global,
                interp.gc_heap_mut(),
                "__gc_native_function",
                crate::object::PropertyDescriptor::data(native, true, true, true)
            )
            .expect("fixture property allocation")
        );

        interp.force_gc().expect("force GC");

        let rooted = crate::object::get(
            *interp.global_this(),
            interp.gc_heap(),
            "__gc_native_function",
        )
        .expect("native function survives");
        let Some(native) = rooted.as_native_function() else {
            panic!("expected native value after force_gc");
        };
        assert_eq!(native.name_string(interp.gc_heap()), "capture-root");
        let captures = native_function_captures(native, interp.gc_heap());
        assert!(
            captures.first().is_some_and(|v| v.is_object()),
            "rooted native function must trace explicit captures"
        );
    })
}

#[test]
fn regexp_body_survives_force_gc_when_rooted() {
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let units: Vec<u16> = "ab+c".encode_utf16().collect();
    let re = crate::JsRegExp::compile(interp.gc_heap_mut(), &units, "i").expect("regexp");

    let mut global = *interp.global_this();
    assert!(
        crate::object::define_own_property_in_place(
            &mut global,
            interp.gc_heap_mut(),
            "__gc_regexp",
            crate::object::PropertyDescriptor::data(Value::regexp(re), true, true, true)
        )
        .expect("fixture property allocation")
    );
    let _ = re;
    interp.force_gc().expect("force GC");

    let rooted = crate::object::get(*interp.global_this(), interp.gc_heap(), "__gc_regexp")
        .expect("regexp survives");
    let Some(re) = rooted.as_regexp() else {
        panic!("expected regexp root");
    };
    let haystack: Vec<u16> = "abbbc".encode_utf16().collect();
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
