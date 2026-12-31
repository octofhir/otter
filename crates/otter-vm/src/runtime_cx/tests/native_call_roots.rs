//! Native call metadata reloaded after one allocation-driven moving collection.
//!
//! # Contents
//! - Separate receiver and new-target root slots at the host native boundary.
//! - Young-state, exact collection-count and post-move payload observations.
//!
//! # Invariants
//! - The marker lives only in the metadata or the owned argument cells.
//! - No shared Value reference or raw payload borrow crosses collection.
//! - Offset inequality precedes any post-collection type/header access.
//!
//! # See also
//! - with_host_context registers its NativeCallInfo directly.
//! - The existing native_call_info_slots_follow_moving_gc covers forced minors.

use super::{NativeCallInfo, NativeCtx};
use crate::{Interpreter, Value, array};

fn metadata_value<const NEW_TARGET: bool>(ctx: &NativeCtx<'_>) -> Value {
    if NEW_TARGET {
        ctx.new_target().expect("constructor metadata slot").get()
    } else {
        ctx.this_value().get()
    }
}

fn exercise_metadata_slot<const NEW_TARGET: bool>() {
    let mut vm = Interpreter::new().expect("fixture interpreter");
    // Prime the ordinary object shape through the same public native owner.
    // This precedes marker construction and never changes the stress policy.
    NativeCtx::with_host_context(&mut vm, NativeCallInfo::default_call(), None, |ctx| {
        ctx.alloc_object()
            .expect("prime ordinary object allocation");
    });
    let marker = vm.with_handle_scope(|vm, scope| {
        let value = vm.scoped_value(scope, Value::number_i32(731));
        let done = vm.scoped_value(scope, Value::boolean(true));
        let array = vm
            .scoped_array_from(scope, &[value, done])
            .expect("young metadata marker");
        vm.escape_scoped(array)
    });
    // NativeCallInfo accepts metadata values directly; this test exercises its
    // storage contract, not JavaScript IsConstructor validation or dispatch.
    let info = if NEW_TARGET {
        NativeCallInfo::construct(Value::undefined(), Some(marker))
    } else {
        NativeCallInfo::call(marker)
    };
    NativeCtx::with_host_context(&mut vm, info, None, |ctx| {
        assert_eq!(ctx.is_construct_call(), NEW_TARGET);
        let before = metadata_value::<NEW_TARGET>(ctx)
            .as_raw_gc()
            .expect("metadata marker is a heap cell");
        assert!(
            ctx.heap().in_young_region(before),
            "metadata marker must be young immediately before allocation"
        );
        let minor_before = ctx.heap_mut().gc_stats().minor_gc_cycles;
        let full_before = ctx.heap_mut().gc_stats().gc_cycles;
        ctx.heap_mut().set_gc_stress(1, false);
        ctx.alloc_object()
            .expect("one collecting native allocation");
        assert_eq!(ctx.heap_mut().gc_stats().minor_gc_cycles, minor_before + 1);
        assert_eq!(ctx.heap_mut().gc_stats().gc_cycles, full_before);
        let moved = metadata_value::<NEW_TARGET>(ctx);
        assert_ne!(
            moved
                .as_raw_gc()
                .expect("rewritten metadata marker")
                .offset(),
            before.offset(),
            "native call metadata must be reloaded after the allocating minor"
        );
        let moved = moved.as_array().expect("relocated metadata marker array");
        array::with_elements(moved, ctx.heap(), |values| {
            assert!(
                values
                    .iter()
                    .eq([Value::number_i32(731), Value::boolean(true)])
            );
        });
    });
}

#[test]
fn native_call_receiver_reloads_after_one_allocating_minor() {
    exercise_metadata_slot::<false>();
}

#[test]
fn native_call_new_target_reloads_after_one_allocating_minor() {
    exercise_metadata_slot::<true>();
}

#[test]
fn owned_arguments_forward_in_place_across_a_minor() {
    let mut vm = Interpreter::new().unwrap();
    vm.gc_heap.set_gc_stress(0, false);
    for count in [1, 2, 3, 8, 9] {
        let marker = vm.with_handle_scope(|vm, scope| {
            let value = vm.scoped_value(scope, Value::number_i32(91));
            let local = vm.scoped_array_from(scope, &[value]).unwrap();
            vm.escape_scoped(local)
        });
        let mut args = smallvec::smallvec![Value::number_i32(8); count];
        args[count - 1] = marker;
        vm.with_native_args(marker, args, |vm, info, args| {
            assert_eq!(args.len(), count);
            let window = args.tail(count - 1).prefix(1);
            let mut forward = args.iter();
            let mut reverse = window.into_iter().rev();
            for _ in 1..count {
                assert_eq!(forward.next(), Some(Value::number_i32(8)));
            }
            let before = window.at(0).as_raw_gc().unwrap();
            vm.collect_minor_tracing_runtime_roots();
            assert_ne!(window.at(0).as_raw_gc(), Some(before));
            assert_eq!(window.at(0), info.receiver());
            assert_eq!(forward.next(), window.first());
            assert_eq!(reverse.next(), window.first());
            assert_eq!(forward.next(), None);
            assert_eq!(reverse.next(), None);
            assert_eq!(
                array::get(window.at(0).as_array().unwrap(), vm.gc_heap(), 0),
                Value::number_i32(91)
            );
        });
        assert!(!vm.gc_heap.has_extra_roots());
    }
}

#[test]
fn immediate_inputs_do_not_publish_a_temporary_source() {
    let mut vm = Interpreter::new().unwrap();
    let args = smallvec::smallvec![Value::number_i32(3), Value::boolean(true)];
    vm.with_native_args(Value::UNDEFINED, args, |vm, info, args| {
        assert!(!vm.gc_heap.has_extra_roots());
        assert!(info.receiver().is_undefined());
        assert_eq!(args.at(0), Value::number_i32(3));
        assert_eq!(args.at(1), Value::boolean(true));
    });
}
