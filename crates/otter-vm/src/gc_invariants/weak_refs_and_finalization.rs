//! WeakRef and FinalizationRegistry GC invariants.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crate::native_value;
use crate::object::OBJECT_BODY_TYPE_TAG;
use crate::test_support::{
    alloc_finalization_registry, alloc_finalization_registry_with_context, alloc_old_object,
    alloc_weak_ref,
};
use crate::weak_refs::{
    FINALIZATION_REGISTRY_BODY_TYPE_TAG, WEAK_REF_BODY_TYPE_TAG, finalization_registry_cell_count,
    finalization_registry_register, finalization_registry_unregister, post_mark_processor,
    take_finalization_jobs, weak_ref_deref,
};
use crate::{ExecutionContext, Interpreter, Value};
use otter_bytecode::BytecodeModule;

fn full_gc_with_roots(
    heap: &mut otter_gc::GcHeap,
    roots: &mut [&mut otter_gc::Gc<()>],
) -> Vec<crate::weak_refs::FinalizationJob> {
    heap.set_post_mark_processor(post_mark_processor);
    let mut visit = |visitor: &mut otter_gc::BodyTracer<'_>| {
        for slot in roots.iter_mut() {
            visitor.handle(*slot);
        }
    };
    heap.collect_full(&mut visit).expect("full gc");
    take_finalization_jobs(heap)
}

fn empty_module() -> BytecodeModule {
    crate::test_support::minimal_bytecode_module("weakref-finalization-test")
}

#[test]
fn weak_ref_does_not_keep_target_alive() {
    let mut heap = crate::object::fixture_heap();
    let target = alloc_old_object(&mut heap).expect("target");
    let weak_ref = alloc_weak_ref(&mut heap, &Value::object(target)).expect("weak ref");
    assert_eq!(weak_ref_deref(weak_ref, &heap), Value::object(target));

    let mut weak_root = weak_ref.erase();
    let jobs = full_gc_with_roots(&mut heap, &mut [&mut weak_root]);
    assert!(jobs.is_empty());
    assert_eq!(weak_ref_deref(weak_ref, &heap), Value::undefined());
    assert_eq!(
        heap.gc_stats().by_type[OBJECT_BODY_TYPE_TAG as usize].live_bytes,
        0
    );
}

#[test]
fn weak_ref_returns_target_while_strongly_rooted() {
    let mut heap = crate::object::fixture_heap();
    let target = alloc_old_object(&mut heap).expect("target");
    let weak_ref = alloc_weak_ref(&mut heap, &Value::object(target)).expect("weak ref");

    let mut weak_root = weak_ref.erase();
    let mut target_root = target.erase();
    let jobs = full_gc_with_roots(&mut heap, &mut [&mut weak_root, &mut target_root]);
    assert!(jobs.is_empty());
    assert_eq!(weak_ref_deref(weak_ref, &heap), Value::object(target));
    assert!(
        heap.gc_stats().by_type[OBJECT_BODY_TYPE_TAG as usize].live_bytes > 0,
        "strong root should keep target object live"
    );
}

#[test]
fn weak_ref_target_becomes_unavailable_after_force_gc() {
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let target = alloc_old_object(interp.gc_heap_mut()).expect("target");
    let weak_ref = alloc_weak_ref(interp.gc_heap_mut(), &Value::object(target)).expect("weak ref");
    let mut global = interp.global_this();
    assert!(
        crate::object::define_own_property_in_place(
            &mut global,
            interp.gc_heap_mut(),
            "wr",
            crate::object::PropertyDescriptor::data(Value::weak_ref(weak_ref), true, true, true)
        )
        .expect("fixture property allocation")
    );

    interp.force_gc().expect("force GC");
    assert_eq!(
        weak_ref_deref(weak_ref, interp.gc_heap()),
        Value::undefined()
    );
}

#[test]
fn finalization_registry_registers_without_strong_target_retention() {
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let calls = Arc::new(AtomicUsize::new(0));
    let callback = native_value(interp.gc_heap_mut(), "cleanup", {
        let calls = Arc::clone(&calls);
        move |_, _, _| {
            calls.fetch_add(1, Ordering::Relaxed);
            Ok(Value::undefined())
        }
    })
    .expect("native cleanup");
    let registry = alloc_finalization_registry(interp.gc_heap_mut(), callback).expect("registry");
    let mut global = interp.global_this();
    assert!(
        crate::object::define_own_property_in_place(
            &mut global,
            interp.gc_heap_mut(),
            "registry",
            crate::object::PropertyDescriptor::data(
                Value::finalization_registry(registry),
                true,
                true,
                true
            )
        )
        .expect("fixture property allocation")
    );
    // Stabilise the baseline before measuring: bootstrap creates
    // transient `ObjectBody` allocations (intermediate descriptor
    // values, intern-time scratch shapes, etc.) that are unreachable
    // but not yet collected. Force a GC so the baseline reflects the
    // actual reachable set, and the post-`register` GC can be
    // compared apples-to-apples.
    interp.force_gc().expect("force GC");
    let baseline_object_live_bytes =
        interp.gc_heap_mut().gc_stats().by_type[OBJECT_BODY_TYPE_TAG as usize].live_bytes;
    let target = alloc_old_object(interp.gc_heap_mut()).expect("target");
    finalization_registry_register(
        registry,
        interp.gc_heap_mut(),
        &Value::object(target),
        Value::boolean(true),
        None,
    )
    .expect("register");

    interp.force_gc().expect("force GC");
    assert!(interp.microtasks().has_pending_sync());
    assert!(
        interp.gc_heap_mut().gc_stats().by_type[OBJECT_BODY_TYPE_TAG as usize].live_bytes
            <= baseline_object_live_bytes,
        "registry cell must not strongly retain target"
    );

    interp
        .drain_microtasks(|_, _| Ok(false))
        .expect("drain cleanup");
    interp.force_gc().expect("force GC");
    interp
        .drain_microtasks(|_, _| Ok(false))
        .expect("second drain");
    assert_eq!(
        calls.load(Ordering::Relaxed),
        1,
        "finalizer should enqueue at most once"
    );
}

#[test]
fn dropped_finalization_registry_self_cycle_is_reaped() {
    let mut heap = crate::object::fixture_heap();
    let target = alloc_old_object(&mut heap).expect("target");
    let callback = native_value(&mut heap, "cleanup", |_, _, _| Ok(Value::undefined()))
        .expect("native cleanup");
    let registry = alloc_finalization_registry(&mut heap, callback).expect("registry");
    finalization_registry_register(
        registry,
        &mut heap,
        &Value::object(target),
        Value::finalization_registry(registry),
        None,
    )
    .expect("register");
    assert!(heap.gc_stats().by_type[FINALIZATION_REGISTRY_BODY_TYPE_TAG as usize].live_bytes > 0);

    let jobs = full_gc_with_roots(&mut heap, &mut []);
    assert!(
        jobs.is_empty(),
        "dead registries must not enqueue callbacks while swept"
    );
    assert_eq!(
        heap.gc_stats().by_type[FINALIZATION_REGISTRY_BODY_TYPE_TAG as usize].live_bytes,
        0,
        "registry self-cycle through held value should be reclaimed"
    );
}

#[test]
fn finalization_registry_schedules_cleanup_microtask() {
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let calls = Arc::new(AtomicUsize::new(0));
    let seen_held = Arc::new(AtomicBool::new(false));
    let callback = {
        let calls = Arc::clone(&calls);
        let seen_held = Arc::clone(&seen_held);
        native_value(interp.gc_heap_mut(), "cleanup", move |_, args, _| {
            calls.fetch_add(1, Ordering::Relaxed);
            seen_held.store(
                args.first().is_some_and(|v| v.as_boolean() == Some(true)),
                Ordering::Relaxed,
            );
            Ok(Value::undefined())
        })
        .expect("native cleanup")
    };
    let registry = alloc_finalization_registry(interp.gc_heap_mut(), callback).expect("registry");
    let target = alloc_old_object(interp.gc_heap_mut()).expect("target");
    finalization_registry_register(
        registry,
        interp.gc_heap_mut(),
        &Value::object(target),
        Value::boolean(true),
        None,
    )
    .expect("register");
    let mut global = interp.global_this();
    assert!(
        crate::object::define_own_property_in_place(
            &mut global,
            interp.gc_heap_mut(),
            "registry",
            crate::object::PropertyDescriptor::data(
                Value::finalization_registry(registry),
                true,
                true,
                true
            )
        )
        .expect("fixture property allocation")
    );

    interp.force_gc().expect("force GC");
    assert_eq!(
        calls.load(Ordering::Relaxed),
        0,
        "cleanup must not run during raw GC"
    );
    assert!(interp.microtasks().has_pending_sync());
    interp
        .drain_microtasks(|_, _| Ok(false))
        .expect("drain finalization callback");
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    assert!(seen_held.load(Ordering::Relaxed));

    interp.force_gc().expect("force GC");
    interp
        .drain_microtasks(|_, _| Ok(false))
        .expect("second drain");
    assert_eq!(
        calls.load(Ordering::Relaxed),
        1,
        "cleanup should run exactly once"
    );
}

#[test]
fn finalization_callback_cannot_observe_collected_target_through_weak_ref() {
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let observed_undefined = Arc::new(AtomicBool::new(false));
    let callback = {
        let observed_undefined = Arc::clone(&observed_undefined);
        native_value(interp.gc_heap_mut(), "cleanup", move |ctx, args, _| {
            let interp = ctx.interp_mut();
            let Some(weak_ref) = args.first().and_then(|v| v.as_weak_ref()) else {
                return Ok(Value::undefined());
            };
            observed_undefined.store(
                weak_ref_deref(weak_ref, interp.gc_heap()) == Value::undefined(),
                Ordering::Relaxed,
            );
            Ok(Value::undefined())
        })
        .expect("native cleanup")
    };
    let registry = alloc_finalization_registry(interp.gc_heap_mut(), callback).expect("registry");
    let target = alloc_old_object(interp.gc_heap_mut()).expect("target");
    let weak_ref = alloc_weak_ref(interp.gc_heap_mut(), &Value::object(target)).expect("weak ref");
    finalization_registry_register(
        registry,
        interp.gc_heap_mut(),
        &Value::object(target),
        Value::weak_ref(weak_ref),
        None,
    )
    .expect("register");
    let mut global = interp.global_this();
    assert!(
        crate::object::define_own_property_in_place(
            &mut global,
            interp.gc_heap_mut(),
            "registry",
            crate::object::PropertyDescriptor::data(
                Value::finalization_registry(registry),
                true,
                true,
                true
            )
        )
        .expect("fixture property allocation")
    );

    interp.force_gc().expect("force GC");
    interp
        .drain_microtasks(|_, _| Ok(false))
        .expect("drain finalization callback");
    assert!(observed_undefined.load(Ordering::Relaxed));
}

#[test]
fn finalization_cleanup_job_carries_registry_context() {
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let called = Arc::new(AtomicBool::new(false));
    let callback = native_value(interp.gc_heap_mut(), "cleanup", {
        let called = Arc::clone(&called);
        move |_, _, _| {
            called.store(true, Ordering::Relaxed);
            Ok(Value::undefined())
        }
    })
    .expect("native cleanup");
    let registry = alloc_finalization_registry_with_context(
        interp.gc_heap_mut(),
        callback,
        Some(
            ExecutionContext::from_module(
                empty_module(),
                crate::source_registry::SourceRegistry::default(),
            )
            .expect("valid bytecode fixture"),
        ),
    )
    .expect("registry");
    let target = alloc_old_object(interp.gc_heap_mut()).expect("target");
    finalization_registry_register(
        registry,
        interp.gc_heap_mut(),
        &Value::object(target),
        Value::undefined(),
        None,
    )
    .expect("register");
    let mut global = interp.global_this();
    assert!(
        crate::object::define_own_property_in_place(
            &mut global,
            interp.gc_heap_mut(),
            "registry",
            crate::object::PropertyDescriptor::data(
                Value::finalization_registry(registry),
                true,
                true,
                true
            )
        )
        .expect("fixture property allocation")
    );

    interp.force_gc().expect("force GC");
    interp
        .drain_microtasks(|_, _| Ok(false))
        .expect("cleanup job should carry its own context");
    assert!(called.load(Ordering::Relaxed));
}

#[test]
fn pending_finalization_microtask_roots_held_value_across_next_gc() {
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let observed_undefined = Arc::new(AtomicBool::new(false));
    let callback = {
        let observed_undefined = Arc::clone(&observed_undefined);
        native_value(interp.gc_heap_mut(), "cleanup", move |ctx, args, _| {
            let interp = ctx.interp_mut();
            let Some(weak_ref) = args.first().and_then(|v| v.as_weak_ref()) else {
                return Ok(Value::undefined());
            };
            observed_undefined.store(
                weak_ref_deref(weak_ref, interp.gc_heap()) == Value::undefined(),
                Ordering::Relaxed,
            );
            Ok(Value::undefined())
        })
        .expect("native cleanup")
    };
    let registry = alloc_finalization_registry(interp.gc_heap_mut(), callback).expect("registry");
    let target = alloc_old_object(interp.gc_heap_mut()).expect("target");
    let weak_ref = alloc_weak_ref(interp.gc_heap_mut(), &Value::object(target)).expect("weak ref");
    finalization_registry_register(
        registry,
        interp.gc_heap_mut(),
        &Value::object(target),
        Value::weak_ref(weak_ref),
        None,
    )
    .expect("register");
    let mut global = interp.global_this();
    assert!(
        crate::object::define_own_property_in_place(
            &mut global,
            interp.gc_heap_mut(),
            "registry",
            crate::object::PropertyDescriptor::data(
                Value::finalization_registry(registry),
                true,
                true,
                true
            )
        )
        .expect("fixture property allocation")
    );

    interp.force_gc().expect("force GC");
    assert!(interp.microtasks().has_pending_sync());
    interp.force_gc().expect("force GC");
    interp
        .drain_microtasks(|_, _| Ok(false))
        .expect("drain finalization callback");
    assert!(observed_undefined.load(Ordering::Relaxed));
}

#[test]
fn cleanup_callback_allocates_only_after_raw_gc_sweep_boundary() {
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let allocated_after_gc = Arc::new(AtomicBool::new(false));
    let callback = native_value(interp.gc_heap_mut(), "cleanup", {
        let allocated_after_gc = Arc::clone(&allocated_after_gc);
        move |ctx, _, _| {
            let _allocated = ctx.alloc_object()?;
            allocated_after_gc.store(true, Ordering::Relaxed);
            Ok(Value::undefined())
        }
    })
    .expect("native cleanup");
    let registry = alloc_finalization_registry(interp.gc_heap_mut(), callback).expect("registry");
    let target = alloc_old_object(interp.gc_heap_mut()).expect("target");
    finalization_registry_register(
        registry,
        interp.gc_heap_mut(),
        &Value::object(target),
        Value::boolean(true),
        None,
    )
    .expect("register");
    let mut global = interp.global_this();
    assert!(
        crate::object::define_own_property_in_place(
            &mut global,
            interp.gc_heap_mut(),
            "registry",
            crate::object::PropertyDescriptor::data(
                Value::finalization_registry(registry),
                true,
                true,
                true
            )
        )
        .expect("fixture property allocation")
    );

    interp.force_gc().expect("force GC");
    assert!(
        !allocated_after_gc.load(Ordering::Relaxed),
        "raw GC must only enqueue cleanup and must not run user callback"
    );
    interp
        .drain_microtasks(|_, _| Ok(false))
        .expect("drain finalization callback");
    assert!(allocated_after_gc.load(Ordering::Relaxed));
}

#[test]
fn finalization_registry_unregister_token_removes_cells() {
    let mut heap = crate::object::fixture_heap();
    let callback = native_value(&mut heap, "cleanup", |_, _, _| Ok(Value::undefined()))
        .expect("native cleanup");
    let registry = alloc_finalization_registry(&mut heap, callback).expect("registry");
    let target = alloc_old_object(&mut heap).expect("target");
    let token = alloc_old_object(&mut heap).expect("token");
    finalization_registry_register(
        registry,
        &mut heap,
        &Value::object(target),
        Value::boolean(false),
        Some(&Value::object(token)),
    )
    .expect("register");
    assert_eq!(finalization_registry_cell_count(registry, &heap), 1);
    assert!(
        finalization_registry_unregister(registry, &mut heap, &Value::object(token))
            .expect("unregister")
    );
    assert_eq!(finalization_registry_cell_count(registry, &heap), 0);
}

#[test]
fn weak_finalization_registry_stops_scheduling_after_last_registry_dies() {
    let mut heap = crate::object::fixture_heap();
    assert!(!heap.has_finalization_registries());
    let target = alloc_old_object(&mut heap).expect("target");
    let _weak_ref = alloc_weak_ref(&mut heap, &Value::object(target)).expect("weak ref");
    assert_eq!(heap.weak_ref_count(), 1);
    assert_eq!(
        heap.gc_stats().by_type[WEAK_REF_BODY_TYPE_TAG as usize].alloc_count_total,
        1
    );

    full_gc_with_roots(&mut heap, &mut []);
    assert_eq!(heap.weak_ref_count(), 0);
    assert!(!heap.has_finalization_registries());

    let callback = native_value(&mut heap, "cleanup", |_, _, _| Ok(Value::undefined()))
        .expect("native cleanup");
    let registry = alloc_finalization_registry(&mut heap, callback).expect("registry");
    assert_eq!(heap.finalization_registry_count(), 1);
    assert!(heap.has_finalization_registries());
    let mut registry_root = registry.erase();
    full_gc_with_roots(&mut heap, &mut [&mut registry_root]);
    assert_eq!(
        heap.gc_stats().by_type[FINALIZATION_REGISTRY_BODY_TYPE_TAG as usize].alloc_count_total,
        1
    );
    assert!(heap.has_finalization_registries());
    full_gc_with_roots(&mut heap, &mut []);
    assert!(!heap.has_finalization_registries());
}
