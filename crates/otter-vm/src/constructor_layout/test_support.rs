//! Finalized receiver families for interpreter and native entry tests.
//!
//! # Contents
//! - [finalize] completes seven real allocation tickets and prepares the root.
//!
//! # Invariants
//! The caller roots both input values. No provisional receiver is reused.
//! Preparation belongs to the live root and instance prototype chain.
//!
//! # See also
//! [super::completion] and [super::admission].

use super::{ConstructorLayout, ConstructorLayoutBody};
use crate::{
    Interpreter, Value,
    heap_read::{CurrentMutation as _, CurrentPayload as _},
    native_abi::{Frame, VmFrameHeader},
    object,
};

pub(crate) fn finalize(
    vm: &mut Interpreter,
    target: Value,
    prototype: Value,
    fid: u32,
) -> ConstructorLayout {
    vm.with_handle_scope(|vm, scope| {
        let target = vm.scoped_value(scope, target);
        let prototype = vm.scoped_value(scope, prototype);
        let layout = vm
            .constructor_layout_for_receiver(
                fid,
                vm.escape_scoped(target),
                vm.escape_scoped(prototype),
                |_, _| 4,
            )
            .unwrap();
        let provisional = vm.gc_heap.read_payload(layout, ConstructorLayoutBody::root);
        for _ in 0..7 {
            let receiver = vm.alloc_shaped_object(provisional).unwrap();
            let receiver = vm.scoped_value(scope, Value::object(receiver));
            let mut frame = Frame::new(
                VmFrameHeader::interpreter(fid, 0),
                0,
                vm.escape_scoped(target),
                vm.escape_scoped(receiver),
            );
            frame.set_construct();
            frame.construct_layout.set(layout);
            frame.construct_receiver.set(vm.escape_scoped(receiver));
            vm.complete_constructor_layout(&mut frame);
        }
        vm.constructor_layout_for_receiver(
            fid,
            vm.escape_scoped(target),
            vm.escape_scoped(prototype),
            |_, _| panic!("existing family bound never reruns"),
        )
        .unwrap();
        let root = vm.gc_heap.read_payload(layout, ConstructorLayoutBody::root);
        let mut proto = vm.escape_scoped(prototype).as_object().unwrap();
        vm.migrate_slow_to_fast(&mut proto);
        assert!(ConstructorLayoutBody::preparation_chain_is_ordinary(
            Value::object(proto),
            &vm.gc_heap
        ));
        let validity = object::prototype_validity::chain_validity(proto, &vm.gc_heap).unwrap();
        vm.gc_heap.store_with(
            layout,
            root,
            (4, validity),
            |body, root, (capacity, validity)| body.publish_preparation(root, capacity, validity),
        );
        layout
    })
}
