//! Register calls at the trampoline boundary.
//!
//! # Contents
//! - Passive native completion and fallback.
//! - Borrowed and owned arguments under moving collection.
//!
//! # Invariants
//! A completed call writes once. A staged call retains its original operands.
//!
//! # See also
//! [crate::activation_stack] owns argument publication.

use super::module_with;
use crate::interp::dispatch::OpRun;
use crate::{Interpreter, Value, activation_stack::DispatchFrame, test_support::FrameChainFixture};
use otter_bytecode::wordcode::{ArgumentRegisters, CallKind};
use otter_bytecode::{Instruction, Op, Operand::*};

#[test]
fn passive_call_charges_only_a_hit_and_reads_aliased_actuals_before_writing() {
    let mut vm = Interpreter::new().unwrap();
    let module = module_with(Vec::new(), 2);
    let mut frame = vm.test_frame_for_function(&module.functions[0]).unwrap();
    frame.registers.set(0, Value::number_i32(41)).unwrap();
    frame.registers.set(1, Value::UNDEFINED).unwrap();
    let mut stack = FrameChainFixture::new();
    stack.push(frame);
    let context = vm.link_module(module, Default::default()).unwrap();
    let function = context.exec_function(context.function_base()).unwrap();
    let native =
        crate::NativeFunction::new_static(vm.gc_heap_mut(), "imul", 2, crate::math::native_imul)
            .unwrap();
    let callee = Value::native_function(native);
    let before = vm.work_budget_stats();
    let mut activation = DispatchFrame::current(&mut stack).unwrap();
    let mut run = OpRun::new(&vm, &context, function, &mut activation, 0);
    vm.dispatch_register_call(
        &mut run,
        callee,
        CallKind::Method(Value::UNDEFINED),
        0,
        ArgumentRegisters::Words(&[0, 0]),
        None,
    )
    .unwrap();
    assert_eq!(stack[0].registers.get(0).unwrap().as_f64(), Some(1681.0));
    assert!(!stack.has_pending_call());
    let after = vm.work_budget_stats();
    assert_eq!(after.native_calls, before.native_calls + 1);
    assert_eq!(after.bytecode_calls, before.bytecode_calls);
    assert_eq!(after.work_units_executed, before.work_units_executed + 8);
    let mut activation = DispatchFrame::current(&mut stack).unwrap();
    let mut run = OpRun::new(&vm, &context, function, &mut activation, 0);
    vm.dispatch_register_call(
        &mut run,
        callee,
        CallKind::Plain,
        0,
        ArgumentRegisters::Words(&[0]),
        None,
    )
    .unwrap();
    assert!(stack.has_pending_call());
    assert_eq!(vm.work_budget_stats().native_calls, after.native_calls);
    assert_eq!(stack[0].registers.get(0).unwrap().as_f64(), Some(1681.0));
}

#[test]
fn contiguous_actuals_follow_moving_registers_until_handoff_but_tail_calls_own_a_copy() {
    for (op, indices, borrowed) in [
        (Op::Call, [1, 2, 3], true),
        (Op::Call, [1, 2, 1], false),
        (Op::Call, [3, 2, 1], false),
        (Op::TailCall, [1, 2, 3], false),
    ] {
        let mut vm = Interpreter::new().unwrap();
        vm.gc_heap_mut().set_gc_stress(0, false);
        let mut operands = vec![Register(1), Register(0), ConstIndex(3)];
        operands.extend(indices.map(Register));
        let mut module = module_with(
            vec![
                Instruction {
                    pc: 0,
                    op,
                    operands,
                },
                Instruction {
                    pc: 1,
                    op: Op::Return,
                    operands: vec![Register(1)],
                },
            ],
            4,
        );
        module.functions[0].is_strict = true;
        let mut frame = vm.test_frame_for_function(&module.functions[0]).unwrap();
        let context = vm.link_module(module, Default::default()).unwrap();
        let function = context.exec_function(context.function_base()).unwrap();
        let instruction = function.code.get(0).unwrap();
        let original = Value::object(vm.alloc_bare_object().unwrap());
        frame.registers.copy_from_slice(&[
            Value::function(function.id),
            original,
            Value::number_i32(12),
            Value::number_i32(23),
        ]);
        let mut stack = FrameChainFixture::new();
        stack.push(frame);
        let mut activation = DispatchFrame::current(&mut stack).unwrap();
        let mut run = OpRun::new(&vm, &context, function, &mut activation, 0);
        vm.op_call(&mut run, instruction).unwrap();
        assert!(stack.has_pending_call());
        vm.with_allocation_roots(&stack, |vm| vm.collect_minor_tracing_runtime_roots());
        let moved = stack[0].registers.get(1).unwrap();
        assert_ne!(original, moved);
        for (index, source) in indices.into_iter().enumerate() {
            assert_eq!(
                stack.staged_argument_for_test(index),
                stack[0].registers.get(usize::from(source)).unwrap()
            );
        }
        let packet = stack.take_call().unwrap();
        let parent = stack[0].registers.cells();
        assert_eq!(
            packet.arguments == parent[1..].as_ptr().cast::<Value>(),
            borrowed
        );
        assert_eq!(packet.argument_count, 3);
        assert_eq!(
            packet
                .header
                .flags
                .contains(crate::native_abi::NativeFrameFlags::TAIL_CALL),
            op == Op::TailCall
        );
        assert_eq!(
            packet.return_destination,
            if op == Op::TailCall {
                stack[0].return_destination
            } else {
                1
            }
        );
        assert!(!stack.has_pending_call());
    }
}
