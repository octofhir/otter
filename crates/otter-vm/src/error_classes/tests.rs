//! Intrinsic error registry roots and same-process restore completeness.
//!
//! # Contents
//! - Complete eleven-class constructor/prototype/root contracts and
//!   `%CallSite.prototype%`.
//! - Actual full collection and isolate snapshot restoration.
//!
//! # Invariants
//! - Every observation reloads canonical registry slots after collection.
//! - WebAssembly prototypes are excluded from ErrorData themselves and are
//!   not installed as global identifiers; subclasses retain the original Error.
//! - No raw handle survives a collection in Rust fixture state.
//!
//! # See also
//! - `super::ErrorClassRegistry` owns every traced class slot.

use super::*;
use crate::Interpreter;

fn assert_complete_registry(interp: &Interpreter) {
    let registry = interp.error_classes();
    let heap = interp.gc_heap();
    let mut roots = 0;
    registry.trace_gc_roots(&mut otter_gc::RootTrace::Mark(&mut |_| roots += 1));
    assert_eq!(
        roots, 23,
        "one constructor/prototype pair per intrinsic and %CallSite.prototype%"
    );
    let call_site = registry.call_site_prototype();
    for &(name, _, _) in crate::call_site::METHODS {
        assert!(
            object::get(call_site, heap, name).is_some_and(|method| method.is_callable()),
            "%CallSite.prototype%.{name} survives"
        );
    }
    assert_eq!(ErrorKind::all().len(), 11);
    let mut identities = std::collections::BTreeSet::new();
    for &kind in ErrorKind::all() {
        let constructor = registry.constructor(kind);
        let prototype = registry.prototype(kind);
        assert!(identities.insert(constructor.offset()));
        assert!(identities.insert(prototype.offset()));
        assert_eq!(
            object::get(constructor, heap, "prototype"),
            Some(Value::object(prototype)),
            "{kind:?} constructor owns its current prototype"
        );
        assert_eq!(
            object::get(prototype, heap, "constructor"),
            Some(Value::object(constructor)),
            "{kind:?} prototype owns its current constructor"
        );
        let name = object::get(prototype, heap, "name")
            .expect("intrinsic prototype name")
            .as_string(heap)
            .expect("intrinsic prototype name string")
            .to_lossy_string(heap);
        assert_eq!(name, kind.class_name());
        assert!(
            !crate::object_string_tag::object_has_error_data_value(prototype, interp),
            "{kind:?} prototype does not itself carry ErrorData"
        );
        if kind != ErrorKind::Error {
            assert_eq!(
                object::prototype(constructor, heap),
                Some(registry.constructor(ErrorKind::Error)),
                "{kind:?} intrinsic constructor inherits original Error"
            );
            assert_eq!(
                object::prototype(prototype, heap),
                Some(registry.prototype(ErrorKind::Error)),
                "{kind:?} intrinsic prototype inherits original Error.prototype"
            );
        }
    }
    for kind in [
        ErrorKind::WasmCompileError,
        ErrorKind::WasmLinkError,
        ErrorKind::WasmRuntimeError,
    ] {
        assert_eq!(ErrorKind::from_class_name(kind.class_name()), None);
        assert_eq!(
            object::get(interp.global_this(), heap, kind.class_name()),
            None,
            "WebAssembly class is a namespace intrinsic, not a global binding"
        );
    }
}

#[test]
fn complete_intrinsic_registry_survives_collection_and_snapshot_restore() {
    let snapshot = {
        let mut donor = Interpreter::new().expect("intrinsic bootstrap");
        assert_complete_registry(&donor);
        donor.force_gc().expect("real collection before capture");
        assert_complete_registry(&donor);
        donor
            .capture_isolate_snapshot()
            .expect("actual isolate capture")
    };
    let mut restored =
        Interpreter::from_isolate_snapshot(&snapshot, &otter_resource::ResourceAccount::default())
            .expect("actual isolate restore");
    assert_complete_registry(&restored);
    restored.force_gc().expect("real restored collection");
    assert_complete_registry(&restored);
}

#[test]
fn host_realm_error_registry_survives_moving_bootstrap_and_full_gc() {
    for stride in 1..=16 {
        let mut vm = Interpreter::new().expect("default realm");
        let before = vm.gc_heap_mut().gc_stats().minor_slot_updates;
        vm.gc_heap_mut().set_gc_stress(stride, false);
        let realm = vm.create_host_realm().expect("host realm");
        vm.gc_heap_mut().set_gc_stress(0, false);
        assert!(
            vm.gc_heap_mut().gc_stats().minor_slot_updates > before,
            "stride {stride}"
        );
        vm.force_gc().expect("collect published realms");
        let main = vm.error_classes().constructor(ErrorKind::Error);
        vm.with_host_realm(realm, |vm| {
            assert_ne!(main, vm.error_classes().constructor(ErrorKind::Error));
            assert_complete_registry(vm);
            Ok(())
        })
        .expect("enter host realm");
        assert_complete_registry(&vm);
    }
}
